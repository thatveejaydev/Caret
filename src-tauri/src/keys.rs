//! Keyboard and mouse to VT input encoding (what xterm.js did before).

use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Clone, Copy, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    pub fn now() -> Mods {
        let down = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0 as i32) } < 0;
        Mods { shift: down(VK_SHIFT), ctrl: down(VK_CONTROL), alt: down(VK_MENU) }
    }
    /// xterm modifier parameter (1 = none).
    fn param(&self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8
    }
}

/// Sequence for a non-character key, or None if the key produces a WM_CHAR instead.
pub fn special(vk: VIRTUAL_KEY, m: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let p = m.param();
    let csi_letter = |c: char| -> Vec<u8> {
        if p > 1 {
            format!("\x1b[1;{p}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if p > 1 {
            format!("\x1b[{n};{p}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let ss3 = |c: char| -> Vec<u8> {
        if p > 1 {
            format!("\x1b[1;{p}{c}").into_bytes()
        } else {
            format!("\x1bO{c}").into_bytes()
        }
    };
    Some(match vk {
        VK_UP => csi_letter('A'),
        VK_DOWN => csi_letter('B'),
        VK_RIGHT => csi_letter('C'),
        VK_LEFT => csi_letter('D'),
        VK_HOME => csi_letter('H'),
        VK_END => csi_letter('F'),
        VK_INSERT => tilde(2),
        VK_DELETE => tilde(3),
        VK_PRIOR => tilde(5),
        VK_NEXT => tilde(6),
        VK_F1 => ss3('P'),
        VK_F2 => ss3('Q'),
        VK_F3 => ss3('R'),
        VK_F4 => ss3('S'),
        VK_F5 => tilde(15),
        VK_F6 => tilde(17),
        VK_F7 => tilde(18),
        VK_F8 => tilde(19),
        VK_F9 => tilde(20),
        VK_F10 => tilde(21),
        VK_F11 => tilde(23),
        VK_F12 => tilde(24),
        VK_TAB if m.shift && !m.ctrl => b"\x1b[Z".to_vec(),
        VK_SPACE if m.ctrl && !m.alt => vec![0],
        VK_BACK if m.ctrl && !m.alt => vec![0x08],
        VK_BACK if m.alt => b"\x1b\x7f".to_vec(),
        VK_RETURN if m.alt => b"\x1b\r".to_vec(),
        // Ctrl+2..8 and Ctrl+/ produce control codes in xterm but no WM_CHAR on Windows.
        VIRTUAL_KEY(0x32) if m.ctrl && !m.alt => vec![0],
        VIRTUAL_KEY(0x36) if m.ctrl && !m.alt => vec![0x1e],
        VK_OEM_2 if m.ctrl && !m.alt => vec![0x1f],
        _ => return None,
    })
}

/// Translate a WM_CHAR code unit sequence (already decoded) into bytes for the PTY.
pub fn chars(c: char, alt: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if alt {
        out.push(0x1b);
    }
    match c {
        '\u{8}' => out.push(0x7f), // Backspace sends DEL
        _ => {
            let mut b = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        }
    }
    out
}

/// Mouse report. `button`: 0 left, 1 middle, 2 right, 3 release, 64/65 wheel; `motion` adds 32.
pub fn mouse(sgr: bool, button: u8, motion: bool, release: bool, col: u16, row: u16, m: Mods) -> Vec<u8> {
    let mut b = button as u32 + if motion { 32 } else { 0 };
    b += 4 * m.shift as u32 + 8 * m.alt as u32 + 16 * m.ctrl as u32;
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    if sgr {
        format!("\x1b[<{b};{x};{y}{}", if release { 'm' } else { 'M' }).into_bytes()
    } else {
        let b = if release { 3 + (b & !3) } else { b };
        let enc = |v: u32| (32 + v).min(255) as u8;
        vec![0x1b, b'[', b'M', enc(b), enc(x), enc(y)]
    }
}
