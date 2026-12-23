use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use reqwest::Client;

use crate::settings::Profile;
use crate::translate::{self, Language, Translation};

const RETRY_MIN: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(3600);
const CACHE_SIZE: usize = 50;
const MAX_ENTRY_BYTES: usize = 128 * 1024;

pub struct Router {
    client: Client,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    profiles: Arc<[Profile]>,
    retries: Vec<Option<Retry>>,
    cache: VecDeque<(String, Language, Translation)>,
}

struct Retry {
    after: Instant,
    delay: Duration,
}

impl State {
    fn candidates(&self, now: Instant) -> Vec<usize> {
        let mut order: Vec<_> = (0..self.profiles.len()).collect();
        order.sort_by_key(|&i| self.retries[i].as_ref().is_some_and(|r| r.after > now));
        order
    }

    fn failed(&mut self, index: usize, now: Instant) {
        let delay = self.retries[index]
            .as_ref()
            .map_or(RETRY_MIN, |r| (r.delay * 2).min(RETRY_MAX));
        self.retries[index] = Some(Retry {
            after: now + delay,
            delay,
        });
    }

    fn cached(&mut self, text: &str, language: Language) -> Option<Translation> {
        let index = self
            .cache
            .iter()
            .position(|(key, lang, _)| *lang == language && key == text)?;
        let entry = self.cache.remove(index)?;
        let translation = entry.2.clone();
        self.cache.push_front(entry);
        Some(translation)
    }
}

impl Router {
    pub fn new(client: Client, profiles: &[Profile]) -> Arc<Self> {
        let router = Arc::new(Self {
            client,
            state: Mutex::default(),
        });
        router.set_profiles(profiles);
        router
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn set_profiles(&self, profiles: &[Profile]) {
        let complete = profiles.iter().filter(|p| p.is_complete());
        let mut state = self.lock();
        if complete.clone().eq(state.profiles.iter()) {
            return;
        }
        state.profiles = complete.cloned().collect();
        state.cache.clear();
        state.retries = (0..state.profiles.len()).map(|_| None).collect();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn translate(
        &self,
        text: &str,
        language: Language,
        mut on_progress: impl FnMut(&str) + Send,
    ) -> Result<Translation> {
        let (profiles, candidates) = {
            let mut state = self.lock();
            if let Some(translation) = state.cached(text, language) {
                return Ok(translation);
            }
            (state.profiles.clone(), state.candidates(Instant::now()))
        };
        let mut last_error = None;
        for index in candidates {
            let profile = &profiles[index];
            let result =
                translate::translate(&self.client, text, language, profile, &mut on_progress).await;
            let mut state = self.lock();
            if !Arc::ptr_eq(&profiles, &state.profiles) {
                bail!("接口配置已更改，请重新翻译。");
            }
            match result {
                Ok(translation) => {
                    state.retries[index] = None;
                    if text.len() + translation.text.len() <= MAX_ENTRY_BYTES {
                        state
                            .cache
                            .push_front((text.to_owned(), language, translation.clone()));
                        state.cache.truncate(CACHE_SIZE);
                    }
                    return Ok(translation);
                }
                Err(error) => {
                    state.failed(index, Instant::now());
                    drop(state);
                    log::warn!("{} failed: {error:#}", profile.display_name());
                    on_progress("");
                    last_error = Some(error);
                }
            }
        }
        Err(match last_error {
            None => anyhow!("没有可用的接口配置。"),
            Some(error) if profiles.len() == 1 => error,
            Some(error) => anyhow!("{} 个接口均不可用，最后错误：{error:#}", profiles.len()),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    /// A one-response-per-connection HTTP server; returns its base URL and hit count.
    async fn serve(status: &'static str, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    while !request_complete(&request) {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (url, hits)
    }

    fn request_complete(request: &[u8]) -> bool {
        let text = String::from_utf8_lossy(request);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            return false;
        };
        let length = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_owned())
            })
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        body.len() >= length
    }

    fn profile(url: &str) -> Profile {
        Profile {
            api_base_url: url.into(),
            api_key: "k".into(),
            model: "m".into(),
        }
    }

    #[tokio::test]
    async fn fails_over_and_benches_the_broken_profile() {
        let (broken, broken_hits) = serve("500 Internal Server Error", "boom").await;
        let (healthy, healthy_hits) = serve(
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\ndata: [DONE]\n\n",
        )
        .await;
        let client = Client::builder().no_proxy().build().unwrap();
        let router = Router::new(
            client,
            &[profile(&broken), Profile::default(), profile(&healthy)],
        );
        let english = Language::English;

        let mut seen = Vec::new();
        let translation = router
            .translate("你好", english, |partial| seen.push(partial.to_owned()))
            .await
            .unwrap();
        assert_eq!(translation.text, "Hello");
        assert!(translation.source_is_chinese);
        assert_eq!(seen, ["", "Hello"], "failover clears partial output first");

        router.translate("再见", english, |_| {}).await.unwrap();
        assert_eq!(
            broken_hits.load(Ordering::SeqCst),
            1,
            "benched profile is skipped"
        );
        assert_eq!(healthy_hits.load(Ordering::SeqCst), 2);

        router.translate("你好", english, |_| {}).await.unwrap();
        assert_eq!(
            healthy_hits.load(Ordering::SeqCst),
            2,
            "repeat comes from the cache"
        );
        router
            .translate("你好", Language::Japanese, |_| {})
            .await
            .unwrap();
        assert_eq!(
            healthy_hits.load(Ordering::SeqCst),
            3,
            "cache is per language"
        );

        router.set_profiles(&[profile(&broken)]);
        let error = router
            .translate("你好", Language::English, |_| {})
            .await
            .unwrap_err();
        assert!(error.to_string().contains("500"), "{error:#}");
    }

    #[test]
    fn retries_in_priority_order_only_when_needed() {
        let router = Router::new(Client::new(), &[profile("a"), profile("b"), profile("c")]);
        let now = Instant::now();
        let mut state = router.lock();
        state.failed(0, now);
        assert_eq!(state.candidates(now), [1, 2, 0]);
        assert_eq!(state.candidates(now + RETRY_MIN), [0, 1, 2]);
        state.failed(0, now + RETRY_MIN);
        assert_eq!(state.candidates(now + RETRY_MIN * 2), [1, 2, 0]);
        assert_eq!(state.candidates(now + RETRY_MIN * 3), [0, 1, 2]);
    }

    #[tokio::test]
    async fn changed_profiles_discard_in_flight_results() {
        let (url, _) = serve(
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"old\"}}]}\n\n",
        )
        .await;
        let router = Router::new(
            Client::builder().no_proxy().build().unwrap(),
            &[profile(&url)],
        );
        let (broken, _) = serve("500 Internal Server Error", "changed").await;
        let result = router
            .translate("你好", Language::English, |_| {
                router.set_profiles(&[profile(&broken)]);
            })
            .await;
        assert!(result.is_err());
        assert!(router.lock().cache.is_empty());
    }

    #[tokio::test]
    async fn refuses_without_complete_profiles() {
        let router = Router::new(Client::new(), &[Profile::default()]);
        assert!(
            router
                .translate("hi", Language::English, |_| {})
                .await
                .is_err()
        );
    }
}
