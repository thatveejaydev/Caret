//! Shell profile detection: PowerShell, pwsh, cmd, Git Bash, WSL distros, MSYS2, custom.

use crate::config::Settings;
use serde::Serialize;
use std::collections::BTreeMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub name: String,
    /// Short icon key for the UI: powershell | pwsh | cmd | git | wsl | msys2 | custom
    pub kind: String,
    #[serde(skip)]
    pub command: String,
    #[serde(skip)]
    pub args: Vec<String>,
    #[serde(skip)]
    pub env: BTreeMap<String, String>,
    #[serde(skip)]
    pub cwd: Option<String>,
    /// Executable whose icon represents this shell in the UI.
    #[serde(skip)]
    pub icon: Option<String>,
}

fn p(id: &str, name: &str, kind: &str, command: impl Into<String>, args: &[&str]) -> Profile {
    let command: String = command.into();
    Profile {
        id: id.into(),
        name: name.into(),
        kind: kind.into(),
        command: command.clone(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: BTreeMap::new(),
        cwd: None,
        icon: Some(command.clone()),
    }
}

/// Resolve a custom profile's command to an executable path for its icon.
fn resolve_exe(command: &str) -> Option<String> {
    let p = Path::new(command);
    if p.is_absolute() {
        return p.is_file().then(|| command.to_string());
    }
    let name = if p.extension().is_some() { command.to_string() } else { format!("{command}.exe") };
    find_on_path(&name).map(|p| p.to_string_lossy().into_owned())
}

static DETECTED: OnceLock<Vec<Profile>> = OnceLock::new();

/// Built-in profiles (cached; detection runs once, WSL enumeration takes ~100 ms).
fn detected(settings: &Settings) -> &'static Vec<Profile> {
    DETECTED.get_or_init(|| detect(settings))
}

/// All profiles: detected + custom from settings.json.
pub fn all(settings: &Settings) -> Vec<Profile> {
    let mut list = detected(settings).clone();
    for (i, c) in settings.custom_profiles.iter().enumerate() {
        list.push(Profile {
            id: format!("custom-{i}"),
            name: c.name.clone(),
            kind: "custom".into(),
            command: c.command.clone(),
            args: c.args.clone(),
            env: c.env.clone(),
            cwd: c.cwd.clone(),
            icon: resolve_exe(&c.command),
        });
    }
    list
}

pub fn find(settings: &Settings, id: Option<&str>) -> Option<Profile> {
    let list = all(settings);
    let want = id.map(str::to_string).or_else(|| settings.default_profile.clone());
    want.and_then(|w| list.iter().find(|p| p.id == w).cloned())
        .or_else(|| list.into_iter().next())
}

fn sys32() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    Path::new(&root).join("System32")
}

fn detect(settings: &Settings) -> Vec<Profile> {
    let mut out = Vec::new();

    // PowerShell 7+ (preferred when installed)
    if let Some(pwsh) = find_pwsh() {
        out.push(p("pwsh", "PowerShell 7", "pwsh", pwsh.to_string_lossy(), &["-NoLogo"]));
    }
    let winps = sys32().join(r"WindowsPowerShell\v1.0\powershell.exe");
    if winps.exists() {
        out.push(p("powershell", "Windows PowerShell", "powershell", winps.to_string_lossy(), &["-NoLogo"]));
    }
    let cmd = sys32().join("cmd.exe");
    out.push(p("cmd", "Command Prompt", "cmd", cmd.to_string_lossy(), &[]));

    // Git Bash: launch bash directly (not git-bash.exe / mintty).
    if let Some(git) = find_git() {
        let bash = git.join(r"bin\bash.exe");
        if bash.exists() {
            let mut prof = p("gitbash", "Git Bash", "git", bash.to_string_lossy(), &["--login", "-i"]);
            // bash.exe has a generic icon; git-bash.exe carries the Git Bash one.
            let gb = git.join("git-bash.exe");
            if gb.exists() {
                prof.icon = Some(gb.to_string_lossy().into_owned());
            }
            prof.env.insert("TERM".into(), "xterm-256color".into());
            prof.env.insert("CHERE_INVOKING".into(), "1".into());
            out.push(prof);
        }
    }

    // MSYS2 environments (UCRT64 first).
    for (i, root) in find_msys2(settings).iter().enumerate() {
        let bash = root.join(r"usr\bin\bash.exe");
        let suffix = if i == 0 { String::new() } else { format!(" ({})", root.display()) };
        for (sys, label) in [("UCRT64", "UCRT64"), ("MINGW64", "MINGW64"), ("MSYS", "MSYS")] {
            if sys != "MSYS" && !root.join(sys.to_lowercase()).exists() {
                continue;
            }
            let mut prof = p(
                &format!("msys2-{}-{i}", sys.to_lowercase()),
                &format!("MSYS2 {label}{suffix}"),
                "msys2",
                bash.to_string_lossy(),
                &["--login", "-i"],
            );
            let launcher = root.join(format!("{}.exe", sys.to_lowercase()));
            let launcher = if launcher.exists() { launcher } else { root.join("msys2.exe") };
            if launcher.exists() {
                prof.icon = Some(launcher.to_string_lossy().into_owned());
            }
            prof.env.insert("MSYSTEM".into(), sys.into());
            prof.env.insert("CHERE_INVOKING".into(), "1".into());
            prof.env.insert("TERM".into(), "xterm-256color".into());
            out.push(prof);
        }
    }

    // WSL distributions.
    let wsl = sys32().join("wsl.exe");
    if wsl.exists() {
        for distro in list_wsl_distros(&wsl) {
            let mut prof = p(
                &format!("wsl-{}", distro.to_lowercase()),
                &format!("WSL: {distro}"),
                "wsl",
                wsl.to_string_lossy(),
                &["-d", &distro, "--cd", "~"],
            );
            prof.name = format!("WSL: {distro}");
            out.push(prof);
        }
    }
    out
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|d| d.join(exe)).find(|p| p.is_file())
    })
}

fn find_pwsh() -> Option<PathBuf> {
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let candidate = Path::new(&pf).join(r"PowerShell\7\pwsh.exe");
    if candidate.exists() {
        return Some(candidate);
    }
    find_on_path("pwsh.exe").filter(|p| !p.to_string_lossy().contains("WindowsApps"))
        .or_else(|| find_on_path("pwsh.exe"))
}

fn find_git() -> Option<PathBuf> {
    if let Some(dir) = reg_string(true, r"SOFTWARE\GitForWindows", "InstallPath")
        .or_else(|| reg_string(false, r"SOFTWARE\GitForWindows", "InstallPath"))
    {
        let d = PathBuf::from(dir);
        if d.exists() {
            return Some(d);
        }
    }
    let mut candidates = vec![];
    for var in ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"] {
        if let Ok(v) = std::env::var(var) {
            candidates.push(Path::new(&v).join("Git"));
            candidates.push(Path::new(&v).join(r"Programs\Git"));
        }
    }
    if let Some(git) = find_on_path("git.exe") {
        // ...\Git\cmd\git.exe -> ...\Git
        if let Some(root) = git.parent().and_then(|p| p.parent()) {
            candidates.push(root.to_path_buf());
        }
    }
    candidates.into_iter().find(|c| c.join(r"bin\bash.exe").exists())
}

fn find_msys2(settings: &Settings) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = settings.msys2_roots.iter().map(PathBuf::from).collect();
    // Common locations on every fixed drive.
    for d in drives() {
        for sub in ["msys64", r"tools\msys64", r"tools\msys2", "msys2"] {
            roots.push(PathBuf::from(format!("{d}:\\{sub}")));
        }
    }
    if let Ok(scoop) = std::env::var("USERPROFILE") {
        roots.push(Path::new(&scoop).join(r"scoop\apps\msys2\current"));
    }
    // Uninstall registry entries written by the MSYS2 installer.
    roots.extend(msys2_from_uninstall_keys());

    let mut seen = Vec::<String>::new();
    roots
        .into_iter()
        .filter(|r| r.join(r"usr\bin\bash.exe").exists())
        .filter(|r| {
            let key = r.to_string_lossy().to_lowercase();
            if seen.contains(&key) { false } else { seen.push(key); true }
        })
        .collect()
}

fn drives() -> Vec<char> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i) as char).collect()
}

fn list_wsl_distros(wsl: &Path) -> Vec<String> {
    let out = match std::process::Command::new(wsl)
        .args(["-l", "-q"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        _ => return vec![],
    };
    // wsl.exe prints UTF-16LE.
    let u16s: Vec<u16> = out.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&u16s)
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\0').to_string())
        .filter(|l| !l.is_empty() && !l.starts_with("docker-desktop"))
        .collect()
}

// ---- registry helpers -------------------------------------------------------

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Registry::*;

fn reg_string(hklm: bool, subkey: &str, value: &str) -> Option<String> {
    let root = if hklm { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(subkey),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn msys2_from_uninstall_keys() -> Vec<PathBuf> {
    let mut out = vec![];
    let bases = [
        (HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Uninstall"),
        (HKEY_LOCAL_MACHINE, r"Software\Microsoft\Windows\CurrentVersion\Uninstall"),
        (HKEY_LOCAL_MACHINE, r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"),
    ];
    for (root, base) in bases {
        let mut hkey = HKEY::default();
        if unsafe { RegOpenKeyExW(root, &HSTRING::from(base), Some(0), KEY_READ, &mut hkey) }.is_err() {
            continue;
        }
        let mut i = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let r = unsafe {
                RegEnumKeyExW(hkey, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None)
            };
            if r.is_err() {
                break;
            }
            i += 1;
            let sub = String::from_utf16_lossy(&name[..len as usize]);
            let full = format!("{base}\\{sub}");
            let is_hklm = root == HKEY_LOCAL_MACHINE;
            if let Some(dn) = reg_string(is_hklm, &full, "DisplayName") {
                if dn.contains("MSYS2") {
                    if let Some(loc) = reg_string(is_hklm, &full, "InstallLocation") {
                        out.push(PathBuf::from(loc));
                    }
                }
            }
        }
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }
    let _ = PCWSTR::null();
    out
}
