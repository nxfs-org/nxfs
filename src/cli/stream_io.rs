// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

use super::*;

/// Buffer size for send/receive stream I/O (1 MiB).
pub(super) const STREAM_BUF_BYTES: usize = 1 << 20;

/// Tracks framed send-stream record boundaries as raw bytes pass through a
/// `StreamSink` or `StreamSource`.
#[derive(Clone, Copy, Default)]
pub(super) struct FrameTracker {
    pub(super) bytes: u64,
    pub(super) completed_records: u64,
    pub(super) cur_record_index: u64,
    pub(super) cur_record_offset: u64,
    in_record: bool,
    hdr_buf: [u8; RECORD_HEADER_LEN],
    hdr_pos: usize,
    skip_rem: u64,
}

impl FrameTracker {
    pub(super) fn observe(&mut self, data: &[u8]) {
        let mut i = 0;
        while i < data.len() {
            if !self.in_record {
                self.in_record = true;
                self.cur_record_index = self.completed_records;
                self.cur_record_offset = self.bytes + i as u64;
                self.hdr_pos = 0;
                self.skip_rem = 0;
            }
            if self.hdr_pos < RECORD_HEADER_LEN {
                let take = (RECORD_HEADER_LEN - self.hdr_pos).min(data.len() - i);
                let end = self.hdr_pos + take;
                self.hdr_buf[self.hdr_pos..end].copy_from_slice(&data[i..i + take]);
                self.hdr_pos = end;
                i += take;
                if self.hdr_pos == RECORD_HEADER_LEN {
                    let plen = u64::from(u32::from_le_bytes([
                        self.hdr_buf[4],
                        self.hdr_buf[5],
                        self.hdr_buf[6],
                        self.hdr_buf[7],
                    ]));
                    self.skip_rem = plen + RECORD_CRC_LEN as u64;
                }
            } else {
                let rem = usize::try_from(self.skip_rem).unwrap_or(usize::MAX);
                let take = rem.min(data.len() - i);
                self.skip_rem -= take as u64;
                i += take;
                if self.skip_rem == 0 {
                    self.completed_records += 1;
                    self.in_record = false;
                }
            }
        }
        self.bytes += data.len() as u64;
    }
}

/// Buffered `StreamSink` adapter over `std::io::Write`.
pub(super) struct IoSink<W: Write> {
    pub(super) writer: BufWriter<W>,
    pub(super) io_err: Option<io::Error>,
    pub(super) tracker: FrameTracker,
}

impl<W: Write> IoSink<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            writer: BufWriter::with_capacity(STREAM_BUF_BYTES, inner),
            io_err: None,
            tracker: FrameTracker::default(),
        }
    }

    pub(super) fn finish(mut self) -> Result<(W, u64, u64), io::Error> {
        if let Some(e) = self.io_err.take() {
            return Err(e);
        }
        let inner = self
            .writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        Ok((inner, self.tracker.completed_records, self.tracker.bytes))
    }
}

impl<W: Write> StreamSink for IoSink<W> {
    fn write_all(&mut self, buf: &[u8]) -> nxfs::Result<()> {
        match self.writer.write_all(buf) {
            Ok(()) => {
                self.tracker.observe(buf);
                Ok(())
            }
            Err(e) => {
                self.io_err = Some(e);
                Err(NxfsError::Io)
            }
        }
    }
}

/// Buffered `StreamSource` adapter over `std::io::Read`.
pub(super) struct IoSource<'a, R: Read> {
    pub(super) reader: BufReader<R>,
    pub(super) io_err: Option<io::Error>,
    pub(super) tracker: Option<&'a Cell<FrameTracker>>,
}

impl<'a, R: Read> IoSource<'a, R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            reader: BufReader::with_capacity(STREAM_BUF_BYTES, inner),
            io_err: None,
            tracker: None,
        }
    }

    pub(super) fn with_tracker(inner: R, tracker: &'a Cell<FrameTracker>) -> Self {
        Self {
            reader: BufReader::with_capacity(STREAM_BUF_BYTES, inner),
            io_err: None,
            tracker: Some(tracker),
        }
    }
}

impl<R: Read> StreamSource for IoSource<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> nxfs::Result<usize> {
        loop {
            match self.reader.read(buf) {
                Ok(n) => {
                    if let Some(cell) = self.tracker {
                        let mut t = cell.get();
                        t.observe(&buf[..n]);
                        cell.set(t);
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.io_err = Some(e);
                    return Err(NxfsError::Io);
                }
            }
        }
    }
}
