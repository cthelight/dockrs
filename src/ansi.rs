/// Strips ANSI escape sequences (CSI and OSC) from a string.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        let next = chars.peek().copied();
        match next {
            // CSI: ESC [ ... <final byte 0x40..=0x7e>
            Some('[') => {
                chars.next();
                for c2 in chars.by_ref() {
                    if (0x40..=0x7e).contains(&(c2 as u32)) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... (BEL or ESC \)
            Some(']') => {
                chars.next();
                loop {
                    let Some(c2) = chars.next() else { break };
                    if c2 == '\u{07}' {
                        break;
                    }
                    if c2 == '\u{1b}' && chars.peek().copied() == Some('\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_color() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("\x1b[1;32m\x1b[40mok\x1b[0m"), "ok");
    }

    #[test]
    fn strips_osc() {
        assert_eq!(strip_ansi("\x1b]0;title\x07text"), "text");
        assert_eq!(strip_ansi("\x1b]0;title\x1b\\text"), "text");
    }

    #[test]
    fn leaves_plain_text() {
        assert_eq!(strip_ansi("hello world\nline2"), "hello world\nline2");
    }
}
