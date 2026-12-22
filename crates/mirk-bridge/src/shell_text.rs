//! Text in and out of Windows shells. PowerShell and `cmd` write redirected output in the old
//! console code page, which turns `ş`, `ğ` or `→` into other characters; both can be told to use
//! UTF-8. Output then arrives in chunks that may end in the middle of a character.

/// `command` with PowerShell's output set to UTF-8 (the setting ends with that shell).
pub fn powershell_utf8(command: &str) -> String {
    format!(
        "try {{ [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) }} catch {{}}; {command}"
    )
}

/// `command` with the console code page of that `cmd` set to UTF-8.
pub fn cmd_utf8(command: &str) -> String {
    format!("chcp 65001>nul & {command}")
}

/// Decodes a byte stream as UTF-8 without breaking characters that span two reads.
#[derive(Default)]
pub struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        // Only an unfinished character at the very end waits for the next read.
        let mut keep = 0;
        for back in 1..=self.pending.len().min(3) {
            let byte = self.pending[self.pending.len() - back];
            if byte & 0b1100_0000 == 0b1000_0000 {
                continue;
            }
            let length = match byte {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 1,
            };
            if length > back {
                keep = back;
            }
            break;
        }
        let tail = self.pending.split_off(self.pending.len() - keep);
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending = tail;
        text
    }

    /// Whatever is left when the stream ends.
    pub fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_split_between_reads_stay_whole() {
        let text = "Öğrenci → 100% ✓ 😀 bitti";
        for size in 1..=7 {
            let mut chunks = Utf8Chunks::default();
            let mut out = String::new();
            for part in text.as_bytes().chunks(size) {
                out.push_str(&chunks.push(part));
            }
            out.push_str(&chunks.finish());
            assert_eq!(out, text, "chunk size {size}");
        }
    }

    #[test]
    fn invalid_bytes_do_not_hold_back_the_output() {
        let mut chunks = Utf8Chunks::default();
        assert_eq!(chunks.push(b"a\xFFb"), "a\u{FFFD}b");
        assert_eq!(chunks.push(b"\xC4"), "");
        assert_eq!(chunks.finish(), "\u{FFFD}");
    }
}
