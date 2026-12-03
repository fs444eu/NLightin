//! Turn the lighting on at sign-in, Linux (the Windows side is autostart.rs).
//!
//! An XDG autostart entry, ~/.config/autostart/nlightin.desktop, that runs
//! `NLightin --apply --data <settings folder>` when the user signs in: it starts
//! OpenRGB, sets every device to the last saved state and exits. Desktops (and uwsm /
//! systemd's xdg-autostart generator) run these entries. No root: OpenRGB's udev rules
//! give the user the devices. Boot before sign-in and waking from sleep are not covered.

use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum Error {
    /// Kept for the Windows API; never happens here.
    #[allow(dead_code)]
    NotInstalled(PathBuf),
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotInstalled(p) => write!(f, "not installed: {}", p.display()),
            Error::Failed(s) => f.write_str(s),
        }
    }
}

fn entry_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("autostart").join("nlightin.desktop")
}

/// One argument of an Exec= line (Desktop Entry spec): quoted, with ", `, $ and \
/// escaped; % doubled. The file format then escapes \ once more.
fn exec_arg(s: &str) -> String {
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                q.push('\\');
                q.push(c);
            }
            '%' => q.push_str("%%"),
            _ => q.push(c),
        }
    }
    q.push('"');
    q.replace('\\', "\\\\")
}

pub fn entry(exe: &Path, data_dir: &Path) -> String {
    let exec = [exe.display().to_string(), "--apply".into(), "--data".into(), data_dir.display().to_string()]
        .iter()
        .map(|a| exec_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Desktop Entry]\nType=Application\nName=NLightin\nComment=Restore the RGB lighting at sign-in\n\
         Exec={exec}\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    )
}

pub fn enabled() -> bool {
    std::fs::read_to_string(entry_path()).map(|t| !t.lines().any(|l| l.trim() == "Hidden=true")).unwrap_or(false)
}

/// Write / replace the entry for `exe` (None = this binary).
pub fn enable(data_dir: &Path, exe: Option<&Path>) -> Result<(), Error> {
    let exe = exe.map(Path::to_path_buf).or_else(|| std::env::current_exe().ok()).ok_or_else(|| Error::Failed("no executable path".into()))?;
    let path = entry_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Error::Failed(e.to_string()))?;
    }
    std::fs::write(&path, entry(&exe, data_dir)).map_err(|e| Error::Failed(e.to_string()))
}

/// Nothing runs in the background between sign-ins.
#[allow(dead_code)]
pub fn stop() {}

pub fn disable() -> Result<(), Error> {
    match std::fs::remove_file(entry_path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::Failed(e.to_string())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_line_is_quoted() {
        let e = entry(Path::new("/opt/NL light/NLightin"), Path::new("/home/a/.config/nlightin $x 100%"));
        assert!(e.contains(r#"Exec="/opt/NL light/NLightin" "--apply" "--data" "/home/a/.config/nlightin \\$x 100%%""#), "{e}");
        assert!(e.starts_with("[Desktop Entry]\n"));
    }
}
