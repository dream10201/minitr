use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, Theme, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, Window,
    WindowControlArea, actions, canvas, div, px,
};

use super::{Command, UpdateState, config, send};
use crate::hotkey::Trigger;
use crate::platform::clipboard;
use crate::platform::speech::Speaker;
use crate::platform::window::{Handle, Target};
use crate::platform::{input, selection};
use crate::runtime;
use crate::settings::Capture;
use crate::translate::{Language, Translation, is_mainly_chinese, normalize_input};
use crate::update::Pending;

actions!(popup, [Hide, Speak]);

pub const WIDTH: f32 = 460.;
pub const MIN_HEIGHT: f32 = 96.;
const OUTPUT_MAX_HEIGHT: f32 = 420.;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
const CONTEXT: &str = "Popup";

pub fn bind_keys(cx: &mut App) {
    // Bound on the nested input context too, so they win over its own Tab/Escape.
    cx.bind_keys([
        KeyBinding::new("escape", Hide, Some(CONTEXT)),
        KeyBinding::new("escape", Hide, Some("Popup > Input")),
        KeyBinding::new("tab", Speak, Some(CONTEXT)),
        KeyBinding::new("tab", Speak, Some("Popup > Input")),
    ]);
}

enum Phase {
    Idle,
    Translating,
    Done,
    Failed(SharedString),
}

/// The translator window: input on top, translation below, actions in the footer.
pub struct Popup {
    handle: Option<Handle>,
    input: Entity<TextareaState>,
    phase: Phase,
    /// Normalized text of the current or last translation.
    source: String,
    output: SharedString,
    /// Language of the current or last translation.
    language: Language,
    /// The non-Chinese side of the last translation.
    speak_text: Option<String>,
    notice: Option<SharedString>,
    pinned: bool,
    visible: bool,
    speaker: Option<Speaker>,
    speech: Option<Task<()>>,
    /// Clipboard sequence number already consumed, so showing the window only
    /// translates content that is new since.
    clipboard_seen: Rc<Cell<u32>>,
    /// Content size last measured, in physical pixels.
    measured: Rc<Cell<(i32, i32)>>,
    translation: Option<Task<()>>,
    capture: Option<Task<()>>,
    installing: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Popup {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("输入文字，回车翻译")
        });
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    this.capture = None;
                    this.translate(window, cx);
                }
                InputEvent::Change => {
                    this.capture = None;
                    this.clear_result(cx);
                }
                _ => {}
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active()
                    && this.visible
                    && !this.pinned
                    && config(cx).hide_on_focus_lost
                    && !this.handle.is_some_and(Handle::is_foreground)
                {
                    log::info!(target: "hotkey", "hiding on focus loss");
                    this.hide(window, cx);
                }
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            }),
        ];

        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = view.update(cx, |this, cx| this.hide(window, cx));
            false
        });
        let handle = Handle::of(window);
        if let Some(handle) = handle {
            handle.round_corners();
        }

        Self {
            handle,
            input,
            phase: Phase::Idle,
            source: String::new(),
            output: SharedString::default(),
            language: Language::default(),
            speak_text: None,
            notice: None,
            pinned: false,
            visible: false,
            speaker: None,
            speech: None,
            clipboard_seen: Rc::default(),
            measured: Rc::default(),
            translation: None,
            capture: None,
            installing: None,
            _subscriptions: subscriptions,
        }
    }

    /// The global trigger: toggles the window, grabbing the selection on the way in.
    pub fn summon(&mut self, target: Option<Target>, window: &mut Window, cx: &mut Context<Self>) {
        self.capture = None;
        let settings = config(cx);
        // Visible but behind another app: re-capture instead of hiding.
        if self.visible
            && self
                .handle
                .is_some_and(|h| h.is_foreground() && h.is_shown())
        {
            log::info!(target: "hotkey", "hiding active popup");
            self.hide(window, cx);
        } else if let Some(target) = target
            && settings.is_configured()
            && settings.captures().any(Capture::needs_target)
            && !target.is_desktop()
        {
            if target.is_current() {
                log::info!(target: "hotkey", "reading selection");
                self.cancel_translation();
                self.capture(target, window, cx);
            } else {
                self.show(false, window, cx);
            }
        } else {
            self.show(true, window, cx);
        }
    }

    pub fn show(&mut self, translate_clipboard: bool, window: &mut Window, cx: &mut Context<Self>) {
        if translate_clipboard {
            self.capture = None;
        }
        let appearing = !self.visible || !self.handle.is_some_and(Handle::is_shown);
        log::info!(target: "hotkey", "show popup (appearing={appearing})");
        if let Some(handle) = self.handle {
            // Showing re-enters the framework, which may be borrowed here. An
            // appearing window stays cloaked until it sits at the cursor.
            cx.spawn(async move |_, _| {
                if appearing {
                    handle.cloak(true);
                }
                handle.show();
            })
            .detach();
        }
        window.activate_window();
        if let Some(handle) = self.handle {
            // Queued behind the activation, which applies the framework's own
            // initial placement the first time.
            let (width, measured) = self.measured.get();
            let width = width.max(physical(WIDTH, window));
            let height = if measured > 0 {
                measured
            } else {
                physical(MIN_HEIGHT, window)
            };
            cx.spawn(async move |_, _| {
                if appearing {
                    handle.fit(width, height, true);
                    handle.cloak(false);
                }
                log::info!(target: "hotkey", "popup visible={} foreground={}", handle.is_shown(), handle.is_foreground());
            })
            .detach();
        }
        self.visible = true;
        self.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        if translate_clipboard {
            self.translate_clipboard(window, cx);
        }
        cx.notify();
    }

    pub fn hide(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.speech = None;
        if let Some(speaker) = &self.speaker {
            speaker.stop();
        }
        self.capture = None;
        self.cancel_translation();
        self.notice = None;
        self.visible = false;
        if let Some(handle) = self.handle {
            handle.hide();
        }
        cx.notify();
    }

    fn translate_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = config(cx);
        if !settings.captures().any(|c| c == Capture::Clipboard) || !settings.is_configured() {
            return;
        }
        let seen = self.clipboard_seen.clone();
        let executor = cx.background_executor().clone();
        self.capture = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(text) = clipboard::unseen_text(&seen, &executor).await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.auto_translate(text.trim(), window, cx);
                });
            }
        }));
    }

    pub fn clear_result(&mut self, cx: &mut Context<Self>) {
        self.translation = None;
        self.phase = Phase::Idle;
        self.output = SharedString::default();
        self.source.clear();
        self.speak_text = None;
        self.notice = None;
        cx.notify();
    }

    fn cancel_translation(&mut self) {
        if matches!(self.phase, Phase::Translating) {
            self.translation = None;
            self.phase = Phase::Idle;
            self.output = SharedString::default();
        }
    }

    fn capture(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let settings = config(cx);
        let trigger = settings.hot_key;
        if matches!(trigger, Trigger::Chord(..)) {
            input::mask_modifier_release();
        }
        let methods: Vec<_> = settings.captures().collect();
        let seen = self.clipboard_seen.clone();
        let owner = self.handle;
        let executor = cx.background_executor().clone();
        self.capture = Some(cx.spawn_in(window, async move |this, cx| {
            let text = selection::capture(target, owner, &seen, trigger, methods, &executor).await;
            if let Err(error) = this.update_in(cx, |this, window, cx| {
                this.show(false, window, cx);
                if let Some(text) = text {
                    this.auto_translate(text.trim(), window, cx);
                }
            }) {
                log::warn!("cannot show translator after selection capture: {error:#}");
            }
        }));
    }

    fn set_input(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(text.to_owned(), window, cx);
            input.set_selected_range(text.len()..text.len(), cx);
        });
    }

    /// Reuses the finished translation when the text has not changed.
    fn auto_translate(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        let text = normalize_input(text);
        self.set_input(&text, window, cx);
        if matches!(self.phase, Phase::Done)
            && text == self.source
            && self.language == config(cx).foreign_language
        {
            cx.notify();
            return;
        }
        self.start_translation(text, cx);
    }

    fn translate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.input.read(cx).value();
        let text = normalize_input(&raw);
        if text != raw.as_ref() {
            self.set_input(&text, window, cx);
        }
        self.start_translation(text, cx);
    }

    fn start_translation(&mut self, text: String, cx: &mut Context<Self>) {
        if text.is_empty() || matches!(self.phase, Phase::Translating) && text == self.source {
            return;
        }
        if !config(cx).is_configured() {
            self.phase = Phase::Failed("请先配置翻译接口（API 地址 / Key / 模型）。".into());
            send(cx, Command::OpenSettings);
            cx.notify();
            return;
        }

        let language = config(cx).foreign_language;
        self.source = text.clone();
        self.language = language;
        self.phase = Phase::Translating;
        self.output = SharedString::default();
        self.speak_text = None;
        self.notice = None;

        let router = super::router(cx);
        let (mut progress, mut updates) = mpsc::channel::<String>(0);
        let job = runtime::spawn(async move {
            let mut last = None;
            router
                .translate(&text, language, move |partial: &str| {
                    if partial.is_empty() {
                        if last.take().is_some() {
                            let _ = progress.try_send(String::new());
                        }
                    } else if last.is_none_or(|at: Instant| at.elapsed() >= PROGRESS_INTERVAL) {
                        let _ = progress.try_send(partial.to_owned());
                        last = Some(Instant::now());
                    }
                })
                .await
        });
        self.translation = Some(cx.spawn(async move |this, cx| {
            while let Some(partial) = updates.next().await {
                let applied = this.update(cx, |this, cx| {
                    this.output = partial.into();
                    cx.notify();
                });
                if applied.is_err() {
                    return;
                }
            }
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.finish(result, cx));
        }));
        cx.notify();
    }

    fn finish(&mut self, result: anyhow::Result<Translation>, cx: &mut Context<Self>) {
        match result {
            Ok(translation) => {
                self.speak_text = Some(match translation.source_is_chinese {
                    true => translation.text.clone(),
                    false => self.source.clone(),
                });
                self.output = translation.text.into();
                self.phase = Phase::Done;
                if config(cx).auto_copy_result {
                    self.copy();
                }
            }
            Err(error) => {
                self.output = SharedString::default();
                self.phase = Phase::Failed(format!("翻译失败：{error:#}").into());
            }
        }
        cx.notify();
    }

    fn copy(&mut self) {
        if matches!(self.phase, Phase::Done) {
            let copied = self.handle.is_some_and(|owner| {
                clipboard::set_text(owner, &self.output, &self.clipboard_seen)
            });
            self.notice = Some(if copied { "已复制" } else { "复制失败" }.into());
        }
    }

    fn install_update(&mut self, pending: Pending, cx: &mut Context<Self>) {
        let installing = super::install_update(pending, cx);
        self.installing = Some(cx.spawn(async move |this, cx| {
            let result = installing.await;
            let _ = this.update(cx, |this, cx| {
                this.installing = None;
                this.notice = result.err().map(|error| format!("{error:#}").into());
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn speak(&mut self, cx: &mut Context<Self>) {
        let Some(text) = &self.speak_text else { return };
        let speaking = self
            .speaker
            .get_or_insert_with(Speaker::new)
            .speak(text, self.language.tag());
        self.speech = Some(cx.spawn(async move |_, _| {
            if let Err(error) = speaking.await {
                log::warn!("speech failed: {error}");
            }
        }));
    }

    /// Sizes the native window to the content. The canvas fills a wrapper without
    /// border or padding, so its height is the content's natural height; the width
    /// is fixed and never derived from the window, which would feed back on itself.
    /// Compared with the actual client area, so a resize from elsewhere (placement,
    /// DPI change) is undone on the frame it causes.
    fn measure(&self, window: &Window) -> impl IntoElement {
        let handle = self.handle;
        let measured = self.measured.clone();
        let width = physical(WIDTH, window);
        let scale = window.scale_factor();
        canvas(
            move |bounds, _, cx| {
                let height = (bounds.size.height.as_f32() * scale).round() as i32;
                let size = (width, height);
                measured.set(size);
                if let Some(handle) = handle
                    && handle.client_size() != Some(size)
                {
                    // Deferred to the event loop: resizing re-enters the framework.
                    cx.spawn(async move |_| handle.fit(size.0, size.1, false))
                        .detach();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    fn render_output(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let body = match &self.phase {
            Phase::Failed(message) => div().text_color(theme.danger).child(message.clone()),
            _ => div().child(SelectableText::new("translation", self.output.clone())),
        };
        div().px_2().pb_1().child(
            div()
                .rounded(theme.radius)
                .bg(theme.muted)
                .px_3()
                .py_2()
                .max_h(px(OUTPUT_MAX_HEIGHT))
                .overflow_y_scrollbar()
                .child(body),
        )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let text = self.input.read(cx).value();
        let foreign = config(cx).foreign_language.abbreviation();
        let direction = (!text.trim().is_empty()).then(|| match is_mainly_chinese(&text) {
            true => format!("中 → {foreign}"),
            false => format!("{foreign} → 中"),
        });
        let status: Option<SharedString> = match &self.phase {
            Phase::Translating => Some("翻译中…".into()),
            _ => self.notice.clone(),
        };
        let pending = cx.global::<UpdateState>().0.clone();
        let done = matches!(self.phase, Phase::Done);

        h_flex()
            .h(px(36.))
            .px_2()
            .gap_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .when_some(direction, |row, direction| {
                row.child(div().px_1().child(direction))
            })
            .child(
                Button::new("speak")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::Volume2)
                    .tooltip("朗读 (Tab)")
                    .disabled(self.speak_text.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.speak(cx))),
            )
            .child(
                Button::new("copy")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Copy)
                    .tooltip("复制译文")
                    .disabled(!done)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.copy();
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .when_some(status, |row, status| row.child(status))
            .when_some(pending, |row, pending| {
                row.child(
                    Button::new("restart")
                        .ghost()
                        .xsmall()
                        .label(format!("{} 已就绪，点击更新", pending.version))
                        .loading(self.installing.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.install_update(pending.clone(), cx)
                        })),
                )
            })
            .child(
                Button::new("pin")
                    .ghost()
                    .xsmall()
                    .icon(if self.pinned {
                        Lucide::PinOff
                    } else {
                        Lucide::Pin
                    })
                    .tooltip(if self.pinned {
                        "取消固定"
                    } else {
                        "固定：失去焦点时不隐藏"
                    })
                    .selected(self.pinned)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pinned = !this.pinned;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("settings")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Settings)
                    .tooltip("设置")
                    .on_click(|_, _, cx| send(cx, Command::OpenSettings)),
            )
    }
}

impl Render for Popup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let has_output = !self.output.is_empty() || matches!(self.phase, Phase::Failed(_));
        let content = v_flex()
            .w_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme.border)
            .child(div().h(px(8.)).window_control_area(WindowControlArea::Drag))
            .child(
                div()
                    .px_2()
                    .child(Textarea::new(&self.input).appearance(false)),
            )
            .when(has_output, |root| root.child(self.render_output(cx)))
            .child(self.render_footer(cx));
        div()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &Hide, window, cx| this.hide(window, cx)))
            .on_action(cx.listener(|this, _: &Speak, _, cx| this.speak(cx)))
            .relative()
            .w(px(WIDTH))
            .child(self.measure(window))
            .child(content)
    }
}

fn physical(logical: f32, window: &Window) -> i32 {
    (logical * window.scale_factor()).round() as i32
}
