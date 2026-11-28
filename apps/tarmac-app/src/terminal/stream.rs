//! v4 non-authoritative terminal stream state (`docs/app-rust-spec.md` sections 2.4, 2.5 & 3).

#[cfg(test)]
use base64::Engine;
#[cfg(test)]
use base64::engine::general_purpose::STANDARD;
use tarmac_term::{Mode, SNAPSHOT_FORMAT, Terminal};

/// Holds the client-side non-authoritative `tarmac-term::Terminal` and enforces strict sequence
/// order across `snapshot`, `output`, and `resize` events.
pub struct TerminalStream {
    terminal: Terminal,
    seq: Option<u64>,
    ready: bool,
    failed: bool,
}

impl TerminalStream {
    pub fn new(cols: u16, rows: u16) -> Result<Self, String> {
        let terminal =
            Terminal::new(Mode::NonAuthoritative, cols, rows).map_err(|e| e.to_string())?;
        Ok(Self {
            terminal,
            seq: None,
            ready: false,
            failed: false,
        })
    }

    pub fn is_ready(&self) -> bool {
        self.ready && !self.failed
    }

    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    pub fn terminal_mut(&mut self) -> &mut Terminal {
        &mut self.terminal
    }

    pub fn prepare(&mut self) {
        self.seq = None;
        self.ready = false;
        self.failed = false;
    }

    pub fn mark_disconnected(&mut self) {
        self.ready = false;
    }

    /// Restores from a structured snapshot byte slice and records `seq`. Returns the `seq` to `ack`.
    pub fn apply_snapshot_bytes(
        &mut self,
        seq: u64,
        format: u32,
        raw: &[u8],
    ) -> Result<u64, String> {
        if format != SNAPSHOT_FORMAT {
            self.failed = true;
            self.ready = false;
            return Err(format!("不支持的终端快照格式 v{format}"));
        }
        let restored = Terminal::restore(raw, Mode::NonAuthoritative).map_err(|e| {
            self.failed = true;
            self.ready = false;
            format!("终端快照恢复失败：{e}")
        })?;
        self.terminal = restored;
        self.seq = Some(seq);
        self.ready = true;
        self.failed = false;
        Ok(seq)
    }

    #[cfg(test)]
    pub fn apply_snapshot(&mut self, seq: u64, format: u32, data_b64: &str) -> Result<u64, String> {
        if format != SNAPSHOT_FORMAT {
            self.failed = true;
            self.ready = false;
            return Err(format!("不支持的终端快照格式 v{format}"));
        }
        let raw = STANDARD.decode(data_b64.as_bytes()).map_err(|e| {
            self.failed = true;
            self.ready = false;
            format!("终端快照解码失败：{e}")
        })?;
        self.apply_snapshot_bytes(seq, format, &raw)
    }

    /// Applies ordered output byte chunks (`first` .. `first + chunks.len() - 1`) without merging or
    /// re-splitting daemon chunk boundaries (`docs/app-rust-spec.md` section 2.5).
    pub fn apply_output_bytes(&mut self, first: u64, chunks: &[Vec<u8>]) -> Result<u64, String> {
        if self.failed {
            return Err("终端流已处于故障状态".to_owned());
        }
        let Some(prev) = self.seq else {
            self.failed = true;
            self.ready = false;
            return Err("收到回放基点之前的输出增量".to_owned());
        };
        if chunks.is_empty() || first != prev + 1 {
            self.failed = true;
            self.ready = false;
            return Err("终端输出序号不连续，需要重新同步".to_owned());
        }
        let mut next_seq = prev;
        for bytes in chunks {
            // Spec 2.5: feed each daemon record individually; non-authoritative instances never answer.
            let _ = self.terminal.advance(bytes);
            next_seq += 1;
        }
        self.seq = Some(next_seq);
        Ok(next_seq)
    }

    #[cfg(test)]
    pub fn apply_output(&mut self, first: u64, chunks_b64: &[String]) -> Result<u64, String> {
        if self.failed {
            return Err("终端流已处于故障状态".to_owned());
        }
        let Some(prev) = self.seq else {
            self.failed = true;
            self.ready = false;
            return Err("收到回放基点之前的输出增量".to_owned());
        };
        if chunks_b64.is_empty() || first != prev + 1 {
            self.failed = true;
            self.ready = false;
            return Err("终端输出序号不连续，需要重新同步".to_owned());
        }
        let mut decoded = Vec::with_capacity(chunks_b64.len());
        for chunk in chunks_b64 {
            let bytes = STANDARD.decode(chunk.as_bytes()).map_err(|e| {
                self.failed = true;
                self.ready = false;
                format!("终端输出解码失败：{e}")
            })?;
            decoded.push(bytes);
        }
        self.apply_output_bytes(first, &decoded)
    }

    /// Applies an ordered `resize` record (`seq == prev + 1`).
    pub fn apply_resize(&mut self, seq: u64, cols: u16, rows: u16) -> Result<u64, String> {
        if self.failed {
            return Err("终端流已处于故障状态".to_owned());
        }
        let Some(prev) = self.seq else {
            self.failed = true;
            self.ready = false;
            return Err("收到回放基点之前的尺寸变更".to_owned());
        };
        if seq != prev + 1 {
            self.failed = true;
            self.ready = false;
            return Err("终端输出序号不连续，需要重新同步".to_owned());
        }
        self.terminal.resize(cols, rows).map_err(|e| {
            self.failed = true;
            self.ready = false;
            e.to_string()
        })?;
        self.seq = Some(seq);
        Ok(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_output_and_resize_stay_synchronized_and_reject_gaps_or_bad_format() {
        let mut auth = Terminal::new(Mode::Authoritative, 20, 4).unwrap();
        let _ = auth.advance(b"hello ");
        let snap_b64 = STANDARD.encode(auth.snapshot());

        let mut stream = TerminalStream::new(20, 4).unwrap();
        assert!(!stream.is_ready());
        assert_eq!(stream.apply_snapshot(5, SNAPSHOT_FORMAT, &snap_b64), Ok(5));
        assert!(stream.is_ready());
        assert_eq!(stream.terminal().screen_text(4, true).text, "hello\n\n\n");

        let chunk = STANDARD.encode("世界\x1b[6n");
        assert_eq!(stream.apply_output(6, &[chunk]), Ok(6));
        assert_eq!(
            stream.terminal().screen_text(4, true).text,
            "hello 世界\n\n\n"
        );

        assert_eq!(stream.apply_resize(7, 30, 6), Ok(7));
        assert_eq!(
            (stream.terminal().cols(), stream.terminal().rows()),
            (30, 6)
        );

        // Sequence gap triggers fault & disables ready.
        assert!(stream.apply_output(9, &[STANDARD.encode("x")]).is_err());
        assert!(!stream.is_ready());

        // Unsupported snapshot format fails cleanly.
        let mut bad = TerminalStream::new(20, 4).unwrap();
        assert!(bad.apply_snapshot(1, 99, &snap_b64).is_err());
        assert!(!bad.is_ready());
    }
}
