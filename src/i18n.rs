//! Only the human interface follows this process-wide preference.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::{Cli, Settings, read_json_file};

// Library tests do not start the CLI. Keep their language independent of the host.
static CHINESE: AtomicBool = AtomicBool::new(true);

pub fn is_zh() -> bool {
    CHINESE.load(Ordering::Relaxed)
}

#[cfg(any(windows, test))]
fn chinese_language_id(id: u16) -> bool {
    // PRIMARYLANGID(id) == LANG_CHINESE.
    id & 0x3ff == 4
}

#[cfg(windows)]
fn system_chinese() -> bool {
    chinese_language_id(unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() })
}

#[cfg(not(windows))]
fn system_chinese() -> bool {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.is_empty()));
    chinese_locale(locale.as_deref())
}

#[cfg(any(not(windows), test))]
fn chinese_locale(locale: Option<&str>) -> bool {
    locale
        .and_then(|s| s.split(['_', '-', '.', '@']).next())
        .is_some_and(|part| part.eq_ignore_ascii_case("zh"))
}

fn resolve(value: &str, system: bool) -> anyhow::Result<bool> {
    match value {
        "zh" => Ok(true),
        "en" => Ok(false),
        "auto" => Ok(system),
        _ => anyhow::bail!(crate::tr!("core.invalid_language")),
    }
}

pub fn validate(value: &str) -> anyhow::Result<()> {
    resolve(value, false).map(drop)
}

pub fn set(value: &str) -> anyhow::Result<()> {
    let system = system_chinese();
    let chinese = match std::env::var("COVE_LANG") {
        Ok(language) => resolve(&language, system)?,
        Err(std::env::VarError::NotPresent) => resolve(value, system)?,
        Err(error) => return Err(error.into()),
    };
    CHINESE.store(chinese, Ordering::Relaxed);
    Ok(())
}

pub fn configure(cli: &Cli) -> anyhow::Result<()> {
    if std::env::var_os("COVE_LANG").is_some() {
        return set("auto");
    }
    if let Some(path) = Settings::config_file(cli)?
        && path.is_file()
    {
        // Malformed files are diagnosed by the normal loader or /doctor; --help
        // and --list-sessions must remain usable to recover a broken setup.
        if let Ok(file) = read_json_file(&path)
            && let Some(value) = file.get("language")
        {
            return set(value.as_str().unwrap_or_default());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn i18n_ac7_auto_and_explicit_language() {
        assert!(super::chinese_language_id(0x0804));
        assert!(super::chinese_language_id(0x0404));
        assert!(!super::chinese_language_id(0x0409));
        assert!(!super::chinese_language_id(0));
        assert!(super::chinese_locale(Some("zh_CN.UTF-8")));
        assert!(super::chinese_locale(Some("zh-Hant")));
        assert!(!super::chinese_locale(Some("en_US.UTF-8")));
        assert!(!super::chinese_locale(None));
        for system in [true, false] {
            assert_eq!(super::resolve("auto", system).unwrap(), system);
            assert!(super::resolve("zh", system).unwrap());
            assert!(!super::resolve("en", system).unwrap());
            assert!(super::resolve("other", system).is_err());
        }
    }
}
