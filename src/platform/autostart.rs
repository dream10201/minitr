use anyhow::{Context as _, Result, ensure};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HLOCAL, LocalFree, VARIANT_FALSE};
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::{CheckTokenMembership, PSID};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskFolder, ITaskService, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BOOL, BSTR, Interface as _};
use windows_registry::CURRENT_USER;

const NAME: &str = "MiniTranslation";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVAL: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

fn optional<T>(result: windows::core::Result<T>) -> windows::core::Result<Option<T>> {
    match result {
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(None),
        other => other.map(Some),
    }
}

fn registered() -> Result<Option<String>> {
    Ok(optional(
        CURRENT_USER.open(RUN).and_then(|key| key.get_string(NAME)),
    )?)
}

fn command(path: &str) -> Result<String> {
    let command = format!(r#""{path}""#);
    ensure!(
        command.encode_utf16().count() <= 260,
        "程序路径过长，无法设置登录启动"
    );
    Ok(command)
}

fn executable() -> Result<String> {
    std::env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("无法读取程序路径"))
}

fn check_approval() -> Result<()> {
    let approval = optional(
        CURRENT_USER
            .open(APPROVAL)
            .and_then(|key| key.get_value(NAME)),
    )?;
    ensure!(
        !matches!(approval.as_deref(), Some([3 | 7, ..])),
        "Windows 已禁用 MiniTranslation，请在任务管理器的“启动应用”中启用"
    );
    Ok(())
}

pub fn is_enabled() -> Result<bool> {
    let Some(value) = registered()? else {
        return Ok(false);
    };
    if !value.eq_ignore_ascii_case(&command(&executable()?)?) {
        return Ok(false);
    }
    check_approval()?;
    Ok(true)
}

fn register(path: &str) -> Result<()> {
    let value = command(path)?;
    CURRENT_USER.create(RUN)?.set_string(NAME, &value)?;
    ensure!(
        registered()?.as_deref() == Some(&value),
        "登录启动项写入后校验失败"
    );
    check_approval()
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    let path = executable()?;
    if enabled {
        register(&path)?;
    } else if registered()?.is_some_and(|v| v.eq_ignore_ascii_case(&format!(r#""{path}""#))) {
        let key = CURRENT_USER.options().write().open(RUN)?;
        optional(key.remove_value(NAME))?;
    }
    retire_task(&path, false)
}

pub fn migrate() -> Result<()> {
    if registered()?.is_none() {
        retire_task(&executable()?, true)?;
    }
    Ok(())
}

fn retire_task(path: &str, migrate: bool) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let result = (|| {
        let folder = match legacy_task(path) {
            Ok(Some(folder)) => folder,
            Ok(None) => return Ok(()),
            Err(error) => {
                log::warn!("legacy startup task unavailable: {error}");
                return Ok(());
            }
        };
        if migrate {
            register(path)?;
        }
        unsafe { folder.DeleteTask(&BSTR::from(NAME), 0) }.context("无法删除旧版登录任务")
    })();
    unsafe { CoUninitialize() };
    result
}

fn legacy_task(path: &str) -> windows::core::Result<Option<ITaskFolder>> {
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none)?;
        let folder = service.GetFolder(&BSTR::from("\\"))?;
        let Some(task) = optional(folder.GetTask(&BSTR::from(NAME)))? else {
            return Ok(None);
        };
        if !task.Enabled()?.as_bool() {
            return Ok(None);
        }
        let definition = task.Definition()?;
        let mut user = BSTR::new();
        definition.Principal()?.UserId(&mut user)?;
        if !current_user(&user) {
            return Ok(None);
        }
        let actions = definition.Actions()?;
        let triggers = definition.Triggers()?;
        let (mut action_count, mut trigger_count) = (0, 0);
        actions.Count(&mut action_count)?;
        triggers.Count(&mut trigger_count)?;
        if action_count != 1 || trigger_count != 1 {
            return Ok(None);
        }
        let action: IExecAction = actions.get_Item(1)?.cast()?;
        let trigger: ILogonTrigger = triggers.get_Item(1)?.cast()?;
        let mut enabled = VARIANT_FALSE;
        trigger.Enabled(&mut enabled)?;
        let mut program = BSTR::new();
        action.Path(&mut program)?;
        Ok((enabled.as_bool()
            && program
                .to_string()
                .trim_matches('"')
                .eq_ignore_ascii_case(path))
        .then_some(folder))
    }
}

fn current_user(user: &BSTR) -> bool {
    let name = user.to_string();
    if name.starts_with("S-1-") {
        unsafe {
            let mut sid = PSID::default();
            if ConvertStringSidToSidW(user, &mut sid).is_err() {
                return false;
            }
            let mut member = BOOL::default();
            let result = CheckTokenMembership(None, sid, &mut member);
            let _ = LocalFree(Some(HLOCAL(sid.0)));
            return result.is_ok() && member.as_bool();
        }
    }
    let var = |key| std::env::var(key).unwrap_or_default();
    let account = var("USERNAME");
    !account.is_empty()
        && (name.eq_ignore_ascii_case(&account)
            || name.eq_ignore_ascii_case(&format!("{}\\{account}", var("USERDOMAIN"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_unicode_paths_and_bounds_the_windows_command_line() {
        let path = r"C:\Program Files\翻译\MiniTranslation.exe";
        assert_eq!(command(path).unwrap(), format!(r#""{path}""#));
        assert!(command(&"a".repeat(258)).is_ok());
        assert!(command(&"🦀".repeat(130)).is_err());
    }
}
