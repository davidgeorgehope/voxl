//! Fill Password (`fp,<base64-utf8>`): type a password the viewer unlocked with
//! Face ID into whatever has keyboard focus on the Mac (the lock screen, a password
//! field). The password is never logged, line breaks are removed so it can never
//! submit the prompt, and every buffer that held it is cleared afterwards.

use base64::Engine;

/// Longest base64 payload accepted (a password is far shorter).
const MAX_B64: usize = 4096;

/// Placeholder used wherever an `fp,` message might otherwise be shown or logged.
#[cfg(test)]
pub const REDACTED: &str = "fp,<redacted>";

/// True if `t` is a Fill Password message (its payload is secret).
#[cfg(test)]
pub fn is_fill_password(t: &str) -> bool {
    let cmd = t.split_once(',').map(|(c, _)| c).unwrap_or(t);
    cmd.trim() == "fp"
}

/// The message as it may appear in logs: `fp,` payloads are replaced.
#[cfg(test)]
pub fn redact_for_log(t: &str) -> &str {
    if is_fill_password(t) {
        REDACTED
    } else {
        t
    }
}

/// Overwrite `buf` with zeros (volatile, so the write is not optimized away), then clear it.
pub fn zeroize(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        // SAFETY: b points into buf.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

/// Overwrite and clear a String's bytes.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8.
    let mut v = std::mem::take(s).into_bytes();
    zeroize(&mut v);
}

/// Decode an `fp,` payload into the text to type: base64 UTF-8 with every `\r` and
/// `\n` removed. None if it is not valid base64/UTF-8, empty, or too long.
pub fn decode(payload: &str) -> Option<String> {
    let payload = payload.trim();
    if payload.is_empty() || payload.len() > MAX_B64 {
        return None;
    }
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload))
        .ok()?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(t) => t
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .collect::<String>(),
        Err(_) => {
            zeroize(&mut bytes);
            return None;
        }
    };
    zeroize(&mut bytes);
    if text.is_empty() {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    fn b64(s: &str) -> String {
        STANDARD.encode(s.as_bytes())
    }

    #[test]
    fn decodes_base64_utf8() {
        assert_eq!(decode(&b64("hunter2")).as_deref(), Some("hunter2"));
        assert_eq!(decode(&b64("pässwörd €")).as_deref(), Some("pässwörd €"));
        // Unpadded base64 is accepted too.
        let p = b64("abc").trim_end_matches('=').to_string();
        assert_eq!(decode(&p).as_deref(), Some("abc"));
    }

    #[test]
    fn strips_line_breaks_so_it_never_submits() {
        assert_eq!(decode(&b64("pw\n")).as_deref(), Some("pw"));
        assert_eq!(decode(&b64("pw\r\n")).as_deref(), Some("pw"));
        assert_eq!(decode(&b64("a\rb\nc")).as_deref(), Some("abc"));
        assert_eq!(decode(&b64("\n\r")), None);
    }

    #[test]
    fn rejects_bad_payloads() {
        assert_eq!(decode(""), None);
        assert_eq!(decode("!!!not base64!!!"), None);
        assert_eq!(decode(&STANDARD.encode([0xff, 0xfe])), None);
        assert_eq!(decode(&"A".repeat(MAX_B64 + 4)), None);
    }

    #[test]
    fn redacts_fp_messages_only() {
        let secret = format!("fp,{}", b64("hunter2"));
        assert_eq!(redact_for_log(&secret), REDACTED);
        assert!(!redact_for_log(&secret).contains(&b64("hunter2")));
        assert!(is_fill_password("fp"));
        assert_eq!(redact_for_log("c,clipboard"), "c,clipboard");
        assert_eq!(redact_for_log("fpx,1"), "fpx,1");
    }

    #[test]
    fn zeroize_clears() {
        let mut v = b"secret".to_vec();
        zeroize(&mut v);
        assert!(v.is_empty());
        let mut s = String::from("secret");
        zeroize_string(&mut s);
        assert!(s.is_empty());
    }
}
