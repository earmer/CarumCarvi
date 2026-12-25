use std::io::Write;

use crate::{error::Result, geometry::Extent};

pub const SHIFT_L: u32 = 0xffe1;
pub const CONTROL_L: u32 = 0xffe3;
pub const ALT_L: u32 = 0xffe9;
pub const OPTION_L: u32 = 0xffe9;
pub const SUPER_L: u32 = 0xffeb;
pub const COMMAND_L: u32 = 0xffeb;
pub const TAB: u32 = 0xff09;

/// Outgoing RFB input / refresh message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputCommand {
    Pointer { x: u16, y: u16, buttons: u8 },
    Key { keysym: u32, down: bool },
    Refresh { size: Extent, incremental: bool },
}

impl InputCommand {
    pub fn write(self, writer: &mut impl Write) -> Result<()> {
        match self {
            Self::Pointer { x, y, buttons } => {
                writer.write_all(&[5, buttons])?;
                writer.write_all(&x.to_be_bytes())?;
                writer.write_all(&y.to_be_bytes())?;
            }
            Self::Key { keysym, down } => {
                writer.write_all(&[4, u8::from(down), 0, 0])?;
                writer.write_all(&keysym.to_be_bytes())?;
            }
            Self::Refresh { size, incremental } => {
                writer.write_all(&[3, u8::from(incremental), 0, 0, 0, 0])?;
                writer.write_all(&(size.width as u16).to_be_bytes())?;
                writer.write_all(&(size.height as u16).to_be_bytes())?;
            }
        }
        writer.flush()?;
        Ok(())
    }
}

/// Converts a Unicode scalar value to its X11/RFB keysym.
pub fn character_keysym(ch: char) -> u32 {
    let code = ch as u32;
    if code <= 0xff {
        code
    } else {
        0x0100_0000 | code
    }
}

/// Maps a GPUI/platform key name to an X11/RFB keysym.
/// For Mac sessions, Super/Command maps to `COMMAND_L` and Alt/Option maps to `OPTION_L`.
pub fn key_name_to_keysym(key: &str, key_char: Option<&str>, _is_mac_session: bool) -> Option<u32> {
    match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => Some(0xff0d),
        "tab" => Some(TAB),
        "space" | " " => Some(0x0020),
        "backspace" => Some(0xff08),
        "delete" => Some(0xffff),
        "escape" | "esc" => Some(0xff1b),
        "home" => Some(0xff50),
        "left" | "arrowleft" => Some(0xff51),
        "up" | "arrowup" => Some(0xff52),
        "right" | "arrowright" => Some(0xff53),
        "down" | "arrowdown" => Some(0xff54),
        "pageup" => Some(0xff55),
        "pagedown" => Some(0xff56),
        "end" => Some(0xff57),
        "insert" => Some(0xff63),
        "shift" | "shiftleft" => Some(SHIFT_L),
        "shiftright" => Some(0xffe2),
        "control" | "ctrl" | "controlleft" => Some(CONTROL_L),
        "controlright" => Some(0xffe4),
        "alt" | "option" | "altleft" => Some(ALT_L),
        "altright" => Some(0xffea),
        "platform" | "meta" | "super" | "cmd" | "command" | "win" | "metaleft" => Some(COMMAND_L),
        "metaright" => Some(0xffec),
        "capslock" => Some(0xffe5),
        "f1" => Some(0xffbe),
        "f2" => Some(0xffbf),
        "f3" => Some(0xffc0),
        "f4" => Some(0xffc1),
        "f5" => Some(0xffc2),
        "f6" => Some(0xffc3),
        "f7" => Some(0xffc4),
        "f8" => Some(0xffc5),
        "f9" => Some(0xffc6),
        "f10" => Some(0xffc7),
        "f11" => Some(0xffc8),
        "f12" => Some(0xffc9),
        other => {
            if let Some(kc) = key_char {
                let mut chars = kc.chars();
                if let (Some(ch), None) = (chars.next(), chars.next()) {
                    if !ch.is_control() {
                        return Some(character_keysym(ch));
                    }
                }
            }
            let mut chars = other.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                if !ch.is_control() {
                    return Some(character_keysym(ch));
                }
            }
            None
        }
    }
}

/// Sequence of RFB key events to trigger Command-Tab on a remote Mac.
pub fn command_tab_sequence() -> [InputCommand; 4] {
    [
        InputCommand::Key {
            keysym: COMMAND_L,
            down: true,
        },
        InputCommand::Key {
            keysym: TAB,
            down: true,
        },
        InputCommand::Key {
            keysym: TAB,
            down: false,
        },
        InputCommand::Key {
            keysym: COMMAND_L,
            down: false,
        },
    ]
}

/// Built-in macOS shortcuts matching MiniVNC's shortcut menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacShortcut {
    CmdSpace,
    CmdTab,
    CmdC,
    CmdV,
    CmdX,
    CmdA,
    CmdZ,
    CmdShiftZ,
    CmdQ,
    CmdW,
    CmdN,
    CmdS,
    CmdT,
    ForceQuit,
}

impl MacShortcut {
    pub const ALL: [Self; 14] = [
        Self::CmdSpace,
        Self::CmdTab,
        Self::CmdC,
        Self::CmdV,
        Self::CmdX,
        Self::CmdA,
        Self::CmdZ,
        Self::CmdShiftZ,
        Self::CmdQ,
        Self::CmdW,
        Self::CmdN,
        Self::CmdS,
        Self::CmdT,
        Self::ForceQuit,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::CmdSpace => "Cmd+Space (Spotlight)",
            Self::CmdTab => "Cmd+Tab (Switch App)",
            Self::CmdC => "Cmd+C (Copy)",
            Self::CmdV => "Cmd+V (Paste)",
            Self::CmdX => "Cmd+X (Cut)",
            Self::CmdA => "Cmd+A (Select All)",
            Self::CmdZ => "Cmd+Z (Undo)",
            Self::CmdShiftZ => "Cmd+Shift+Z (Redo)",
            Self::CmdQ => "Cmd+Q (Quit)",
            Self::CmdW => "Cmd+W (Close Window)",
            Self::CmdN => "Cmd+N (New)",
            Self::CmdS => "Cmd+S (Save)",
            Self::CmdT => "Cmd+T (New Tab)",
            Self::ForceQuit => "Cmd+Option+Esc (Force Quit)",
        }
    }

    pub fn commands(self) -> Vec<InputCommand> {
        let down = |keysym| InputCommand::Key { keysym, down: true };
        let up = |keysym| InputCommand::Key { keysym, down: false };
        match self {
            Self::CmdSpace => vec![down(COMMAND_L), down(0x0020), up(0x0020), up(COMMAND_L)],
            Self::CmdTab => command_tab_sequence().to_vec(),
            Self::CmdC => vec![down(COMMAND_L), down(b'c' as u32), up(b'c' as u32), up(COMMAND_L)],
            Self::CmdV => vec![down(COMMAND_L), down(b'v' as u32), up(b'v' as u32), up(COMMAND_L)],
            Self::CmdX => vec![down(COMMAND_L), down(b'x' as u32), up(b'x' as u32), up(COMMAND_L)],
            Self::CmdA => vec![down(COMMAND_L), down(b'a' as u32), up(b'a' as u32), up(COMMAND_L)],
            Self::CmdZ => vec![down(COMMAND_L), down(b'z' as u32), up(b'z' as u32), up(COMMAND_L)],
            Self::CmdShiftZ => vec![
                down(COMMAND_L),
                down(SHIFT_L),
                down(b'z' as u32),
                up(b'z' as u32),
                up(SHIFT_L),
                up(COMMAND_L),
            ],
            Self::CmdQ => vec![down(COMMAND_L), down(b'q' as u32), up(b'q' as u32), up(COMMAND_L)],
            Self::CmdW => vec![down(COMMAND_L), down(b'w' as u32), up(b'w' as u32), up(COMMAND_L)],
            Self::CmdN => vec![down(COMMAND_L), down(b'n' as u32), up(b'n' as u32), up(COMMAND_L)],
            Self::CmdS => vec![down(COMMAND_L), down(b's' as u32), up(b's' as u32), up(COMMAND_L)],
            Self::CmdT => vec![down(COMMAND_L), down(b't' as u32), up(b't' as u32), up(COMMAND_L)],
            Self::ForceQuit => vec![
                down(COMMAND_L),
                down(OPTION_L),
                down(0xff1b),
                up(0xff1b),
                up(OPTION_L),
                up(COMMAND_L),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_unicode_and_special_keys() {
        assert_eq!(character_keysym('a'), b'a' as u32);
        assert_eq!(character_keysym('中'), 0x0100_0000 | ('中' as u32));
        assert_eq!(key_name_to_keysym("enter", None, true), Some(0xff0d));
        assert_eq!(key_name_to_keysym("super", None, true), Some(COMMAND_L));
        assert_eq!(key_name_to_keysym("alt", None, true), Some(OPTION_L));
        assert_eq!(key_name_to_keysym("a", Some("A"), false), Some(b'A' as u32));
    }
}
