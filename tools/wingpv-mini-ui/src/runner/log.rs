pub(super) const MAX_LOG_CHARS: usize = 256 * 1024;

/// Strip ANSI / VT100 escape sequences (CSI, OSC, and 2-byte ESC codes) so logs remain readable in GUI text views.
pub fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            // CSI: ESC [ ... <0x40..=0x7E>
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... BEL or ESC \
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Other 2-byte escape sequence
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

pub(super) fn normalize_log_chunk(raw_bytes: &[u8]) -> String {
    let chunk = String::from_utf8_lossy(raw_bytes);
    let cleaned = strip_ansi_escapes(&chunk);
    cleaned.replace("\r\n", "\n").replace('\r', "\n")
}

pub(super) fn append_bounded(target: &mut String, text: &str) {
    target.push_str(text);
    if target.len() > MAX_LOG_CHARS {
        let mut cut = target.len() - MAX_LOG_CHARS;
        while cut < target.len() && !target.is_char_boundary(cut) {
            cut += 1;
        }
        target.drain(..cut);
    }
}
