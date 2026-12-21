use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Strip the verbatim prefix that `fs::canonicalize` adds on Windows.
pub fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("profile name must not be empty".into());
    }
    if name.len() > 80 {
        return Err("profile name is too long (maximum 80 characters)".into());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "invalid profile name '{name}': start with an ASCII letter or digit"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!(
            "invalid profile name '{name}': only ASCII letters, digits, '-', '_' and '.' are allowed"
        ));
    }
    if name.ends_with('.') {
        return Err(format!(
            "invalid profile name '{name}': a name must not end with '.'"
        ));
    }
    // These names are reserved by Windows, even with an extension.
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!(
            "invalid profile name '{name}': reserved on Windows"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        for good in ["default", "work-2", "a_b.c", "A"] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        for bad in [
            "", " work", "-work", "a/b", "a\\b", "a b", "con", "LPT1.txt", "x.",
        ] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn strips_verbatim_prefix() {
        assert_eq!(display_path(Path::new(r"\\?\C:\x\y")), r"C:\x\y");
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\srv\share\x")),
            r"\\srv\share\x"
        );
    }
}
