use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use infer::ContentTypeId;
use sha2::{Digest, Sha256};

use crate::r::fs::content_type_boundary::final_extension;

pub const MIB: usize = 1024 * 1024;
pub const HTTP_UPLOAD_SEGMENT_BYTES: usize = 256 * MIB;
pub const HTTP_UPLOAD_RAM_BUDGET_BYTES: usize = 512 * MIB;
pub const HTTP_UPLOAD_SOFTCAP_BYTES: u64 = 16 * 1024 * (MIB as u64);
pub const HTTP_UPLOAD_RECENT_VISIBLE: usize = 3;
pub const HTTP_UPLOAD_PARTIAL_SAFETY_CAP: usize = 32;

pub fn part_path(target_path: &str, segment_index: u32) -> String {
    format!("{}.part{:03}", target_path, segment_index.saturating_add(1))
}

pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(char::from(HEX[(b >> 4) as usize]));
        out.push(char::from(HEX[(b & 0x0f) as usize]));
    }
    out
}

pub fn hex_decode_32(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[derive(Clone, Copy, Debug)]
pub struct StreamingUtf8Validator {
    valid: bool,
    seen_any: bool,
    carry: [u8; 3],
    carry_len: u8,
}

impl Default for StreamingUtf8Validator {
    fn default() -> Self {
        Self {
            valid: true,
            seen_any: false,
            carry: [0; 3],
            carry_len: 0,
        }
    }
}

impl StreamingUtf8Validator {
    pub fn update(&mut self, mut chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.seen_any = true;
        if !self.valid {
            return;
        }

        if self.carry_len > 0 {
            let existing = self.carry_len as usize;
            let take = core::cmp::min(4usize.saturating_sub(existing), chunk.len());
            let mut combined = [0u8; 4];
            combined[..existing].copy_from_slice(&self.carry[..existing]);
            combined[existing..existing + take].copy_from_slice(&chunk[..take]);
            let total = existing + take;
            match core::str::from_utf8(&combined[..total]) {
                Ok(_) => {
                    self.carry_len = 0;
                    chunk = &chunk[take..];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // Completed one multibyte char and started another inside `combined`.
                        let consumed_from_chunk = valid_up_to.saturating_sub(existing);
                        self.carry_len = 0;
                        chunk = &chunk[consumed_from_chunk..];
                    } else if err.error_len().is_none() {
                        // `chunk` had fewer bytes than needed to finish the codepoint.
                        self.carry[..total].copy_from_slice(&combined[..total]);
                        self.carry_len = total as u8;
                        return;
                    } else {
                        self.valid = false;
                        self.carry_len = 0;
                        return;
                    }
                }
            }
        }

        match core::str::from_utf8(chunk) {
            Ok(_) => {}
            Err(err) => {
                if let Some(_bad_len) = err.error_len() {
                    self.valid = false;
                    self.carry_len = 0;
                } else {
                    let tail = &chunk[err.valid_up_to()..];
                    if tail.len() <= 3 {
                        self.carry[..tail.len()].copy_from_slice(tail);
                        self.carry_len = tail.len() as u8;
                    } else {
                        self.valid = false;
                        self.carry_len = 0;
                    }
                }
            }
        }
    }

    pub fn finish_is_valid(&self) -> bool {
        self.seen_any && self.valid && self.carry_len == 0
    }
}

#[derive(Clone, Debug)]
pub struct SegmentedContentDetector {
    expected_from_ext: Option<ContentTypeId>,
    explicit_blob: bool,
    total_bytes: u64,
    observed_magic: Option<ContentTypeId>,
    inspected_first_chunk: bool,
    utf8: StreamingUtf8Validator,
}

impl SegmentedContentDetector {
    pub fn new(file_name: &str, total_bytes: u64, explicit_blob: bool) -> Self {
        let expected_from_ext = final_extension(file_name)
            .and_then(infer::content_type_from_extension)
            .filter(|&id| id != ContentTypeId::BLOB);
        Self {
            expected_from_ext,
            explicit_blob,
            total_bytes,
            observed_magic: None,
            inspected_first_chunk: false,
            utf8: StreamingUtf8Validator::default(),
        }
    }

    pub fn observe_chunk(&mut self, chunk: &[u8]) {
        if self.explicit_blob || chunk.is_empty() {
            return;
        }
        if !self.inspected_first_chunk {
            self.inspected_first_chunk = true;
            self.observed_magic = detect_prefix_magic(chunk, self.total_bytes);
        }
        if self.expected_from_ext == Some(ContentTypeId::UTF8_TEXT) && self.observed_magic.is_none()
        {
            self.utf8.update(chunk);
        }
    }

    pub fn finish(&self) -> ContentTypeId {
        if self.explicit_blob {
            return ContentTypeId::BLOB;
        }
        let Some(expected) = self.expected_from_ext else {
            return ContentTypeId::BLOB;
        };
        let observed = match self.observed_magic {
            Some(magic) => Some(magic),
            None if expected == ContentTypeId::UTF8_TEXT && self.utf8.finish_is_valid() => {
                Some(ContentTypeId::UTF8_TEXT)
            }
            None => None,
        };
        if observed == Some(expected) {
            expected
        } else {
            ContentTypeId::BLOB
        }
    }
}

fn detect_prefix_magic(first_chunk: &[u8], total_bytes: u64) -> Option<ContentTypeId> {
    if infer::archive::is_ole_compound(first_chunk) {
        return Some(ContentTypeId::OLE_COMPOUND_FILE);
    }
    // `is_trueos_blueprint` checks that the v1 header + payload length fits inside
    // the passed slice; for a segmented >256 MiB Blueprint, compare against `total_bytes`.
    if first_chunk.len() >= 24
        && &first_chunk[..4] == b"TRBP"
        && u16::from_le_bytes([first_chunk[4], first_chunk[5]]) == 1
    {
        let payload_len = u32::from_le_bytes([
            first_chunk[16],
            first_chunk[17],
            first_chunk[18],
            first_chunk[19],
        ]) as u64;
        if 24u64.saturating_add(payload_len) <= total_bytes {
            return Some(ContentTypeId::TRUEOS_BLUEPRINT);
        }
    }
    let sample = &first_chunk[..first_chunk.len().min(64 * 1024)];
    if let Some(kind) = infer::get(sample) {
        let id = kind.content_type_id();
        if id != ContentTypeId::NONE {
            return Some(id);
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct PartialUploadEntry {
    pub id: u64,
    pub root_raw: u32,
    pub root_label: String,
    pub path: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub completed_segments: u32,
    pub active: bool,
    committed_hasher: Sha256,
    pub committed_sha256: [u8; 32],
    detector: SegmentedContentDetector,
    pub updated_at: String,
}

impl PartialUploadEntry {
    pub fn total_segments(&self) -> u32 {
        self.total_bytes
            .div_ceil(HTTP_UPLOAD_SEGMENT_BYTES as u64) as u32
    }

    pub fn committed_bytes(&self) -> u64 {
        (self.completed_segments as u64).saturating_mul(HTTP_UPLOAD_SEGMENT_BYTES as u64)
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.committed_bytes())
    }

    pub fn committed_part_paths(&self) -> Vec<String> {
        (0..self.completed_segments)
            .map(|idx| part_path(self.path.as_str(), idx))
            .collect()
    }

    pub fn committed_sha256_hex(&self) -> String {
        hex_encode_32(&self.committed_sha256)
    }
}

#[derive(Clone, Debug)]
pub struct ResumePlan {
    pub id: u64,
    pub root_raw: u32,
    pub path: String,
    pub total_bytes: u64,
    pub completed_segments: u32,
    pub remaining_bytes: u64,
    pub part_paths: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeError {
    Busy,
    NotFound,
    AlreadyActive,
    OffsetOrSizeMismatch,
    BadHashFormat,
    HashMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForgetError {
    NotFound,
    Active,
}

pub struct UploadManager {
    next_id: u64,
    entries: Vec<PartialUploadEntry>,
}

impl Default for UploadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl UploadManager {
    pub const fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
        }
    }

    pub fn has_active_upload(&self) -> bool {
        self.entries.iter().any(|entry| entry.active)
    }

    pub fn incomplete_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| !entry.active && entry.completed_segments > 0)
            .count()
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        id
    }

    /// Register a new segmented upload (> 256 MiB, <= 16 GiB).
    /// Returns `(upload_id, stale_parts_to_remove)` if an older incomplete upload
    /// at the same `(root_raw, path)` or beyond the safety ceiling was superseded.
    pub fn start_new_upload(
        &mut self,
        root_raw: u32,
        root_label: String,
        path: String,
        file_name: String,
        total_bytes: u64,
        explicit_blob: bool,
        now_label: String,
    ) -> Result<(u64, Vec<(u32, String)>), &'static str> {
        if self.has_active_upload() {
            return Err("upload busy");
        }
        if total_bytes <= HTTP_UPLOAD_SEGMENT_BYTES as u64 {
            return Err("upload fits in direct RAM path");
        }
        if total_bytes > HTTP_UPLOAD_SOFTCAP_BYTES {
            return Err("upload exceeds 16 GiB softcap");
        }

        let mut stale_parts: Vec<(u32, String)> = Vec::new();
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| !entry.active && entry.root_raw == root_raw && entry.path == path)
        {
            let removed = self.entries.remove(pos);
            for part in removed.committed_part_paths() {
                stale_parts.push((removed.root_raw, part));
            }
        }

        while self.incomplete_count() >= HTTP_UPLOAD_PARTIAL_SAFETY_CAP {
            let Some(pos) = self.entries.iter().rposition(|entry| !entry.active) else {
                break;
            };
            let evicted = self.entries.remove(pos);
            for part in evicted.committed_part_paths() {
                stale_parts.push((evicted.root_raw, part));
            }
        }

        let id = self.alloc_id();
        let hasher = Sha256::new();
        let empty_digest: [u8; 32] = hasher.clone().finalize().into();
        let detector = SegmentedContentDetector::new(file_name.as_str(), total_bytes, explicit_blob);
        self.entries.insert(
            0,
            PartialUploadEntry {
                id,
                root_raw,
                root_label,
                path,
                file_name,
                total_bytes,
                completed_segments: 0,
                active: true,
                committed_hasher: hasher,
                committed_sha256: empty_digest,
                detector,
                updated_at: now_label,
            },
        );
        Ok((id, stale_parts))
    }

    pub fn next_segment_part_path(&self, id: u64) -> Option<(u32, String)> {
        let entry = self.entries.iter().find(|entry| entry.id == id)?;
        let idx = entry.completed_segments;
        Some((idx, part_path(entry.path.as_str(), idx)))
    }

    pub fn record_segment_committed(
        &mut self,
        id: u64,
        segment_index: u32,
        segment_bytes: &[u8],
        now_label: String,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        if !entry.active || entry.completed_segments != segment_index {
            return false;
        }
        entry.committed_hasher.update(segment_bytes);
        entry.committed_sha256 = entry.committed_hasher.clone().finalize().into();
        entry.detector.observe_chunk(segment_bytes);
        entry.completed_segments = entry.completed_segments.saturating_add(1);
        entry.updated_at = now_label;
        true
    }

    /// Transition an interrupted active upload into resumable incomplete state
    /// if at least one 256 MiB segment was durably written; otherwise drop it.
    pub fn interrupt_upload(&mut self, id: u64, now_label: String) -> bool {
        let Some(pos) = self.entries.iter().position(|entry| entry.id == id) else {
            return false;
        };
        if self.entries[pos].completed_segments == 0 {
            self.entries.remove(pos);
            return false;
        }
        let mut entry = self.entries.remove(pos);
        entry.active = false;
        entry.updated_at = now_label;
        self.entries.insert(0, entry);
        true
    }

    pub fn prepare_resume(
        &mut self,
        id: u64,
        offset: u64,
        total_bytes: u64,
        sha256_hex: &str,
    ) -> Result<ResumePlan, ResumeError> {
        let expected_hash = hex_decode_32(sha256_hex).ok_or(ResumeError::BadHashFormat)?;
        let Some(pos) = self.entries.iter().position(|entry| entry.id == id) else {
            return Err(ResumeError::NotFound);
        };
        if self.entries[pos].active {
            return Err(ResumeError::AlreadyActive);
        }
        if self.has_active_upload() {
            return Err(ResumeError::Busy);
        }
        let entry = &self.entries[pos];
        if entry.total_bytes != total_bytes || entry.committed_bytes() != offset {
            return Err(ResumeError::OffsetOrSizeMismatch);
        }
        if entry.committed_sha256 != expected_hash {
            return Err(ResumeError::HashMismatch);
        }

        let entry = &mut self.entries[pos];
        entry.active = true;
        Ok(ResumePlan {
            id: entry.id,
            root_raw: entry.root_raw,
            path: entry.path.clone(),
            total_bytes: entry.total_bytes,
            completed_segments: entry.completed_segments,
            remaining_bytes: entry.remaining_bytes(),
            part_paths: entry.committed_part_paths(),
        })
    }

    /// Preview final content identity and committed part paths before writing
    /// the assembled destination file, keeping the partial record intact until
    /// final disk publication succeeds.
    pub fn inspect_final_assembly(
        &self,
        id: u64,
        tail_bytes: &[u8],
    ) -> Option<(String, u64, ContentTypeId, Vec<String>)> {
        let entry = self.entries.iter().find(|entry| entry.id == id)?;
        let mut detector = entry.detector.clone();
        detector.observe_chunk(tail_bytes);
        let content_type = detector.finish();
        Some((
            entry.path.clone(),
            entry.total_bytes,
            content_type,
            entry.committed_part_paths(),
        ))
    }

    pub fn complete_upload(&mut self, id: u64) -> Option<Vec<String>> {
        let pos = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(pos);
        Some(entry.committed_part_paths())
    }

    pub fn forget_upload(&mut self, id: u64) -> Result<(u32, Vec<String>), ForgetError> {
        let Some(pos) = self.entries.iter().position(|entry| entry.id == id) else {
            return Err(ForgetError::NotFound);
        };
        if self.entries[pos].active {
            return Err(ForgetError::Active);
        }
        let entry = self.entries.remove(pos);
        Ok((entry.root_raw, entry.committed_part_paths()))
    }

    pub fn take_superseded_parts(&mut self, root_raw: u32, path: &str) -> Vec<String> {
        let Some(pos) = self
            .entries
            .iter()
            .position(|entry| !entry.active && entry.root_raw == root_raw && entry.path == path)
        else {
            return Vec::new();
        };
        self.entries.remove(pos).committed_part_paths()
    }

    pub fn incomplete_entries(&self) -> Vec<&PartialUploadEntry> {
        self.entries
            .iter()
            .filter(|entry| !entry.active && entry.completed_segments > 0)
            .collect()
    }

    pub fn render_html(&self) -> String {
        let incomplete = self.incomplete_entries();
        if incomplete.is_empty() {
            return String::new();
        }
        let mut out = format!(
            "<section id=\"partial-uploads\"><h2>Partial Uploads ({})</h2><ul>",
            incomplete.len()
        );
        for entry in incomplete.iter().take(HTTP_UPLOAD_RECENT_VISIBLE) {
            render_entry_li(&mut out, entry);
        }
        out.push_str("</ul>");
        if incomplete.len() > HTTP_UPLOAD_RECENT_VISIBLE {
            let extra = incomplete.len() - HTTP_UPLOAD_RECENT_VISIBLE;
            out.push_str(
                format!(
                    "<details><summary>older partial uploads ({})</summary><ul>",
                    extra
                )
                .as_str(),
            );
            for entry in incomplete.iter().skip(HTTP_UPLOAD_RECENT_VISIBLE) {
                render_entry_li(&mut out, entry);
            }
            out.push_str("</ul></details>");
        }
        out.push_str("</section>");
        out
    }
}

fn html_escape_into(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

fn format_mib_label(bytes: u64) -> String {
    let mib_tenths = (bytes.saturating_mul(10)) / (MIB as u64);
    if mib_tenths >= 10_240 {
        let gib_hundredths = (bytes.saturating_mul(100)) / (1024 * (MIB as u64));
        format!("{}.{:02} GiB", gib_hundredths / 100, gib_hundredths % 100)
    } else {
        format!("{}.{} MiB", mib_tenths / 10, mib_tenths % 10)
    }
}

fn render_entry_li(out: &mut String, entry: &PartialUploadEntry) {
    let sha_hex = entry.committed_sha256_hex();
    let short_sha = &sha_hex[..12];
    let committed = entry.committed_bytes();
    out.push_str("<li class=\"partial-upload\" data-upload-id=\"");
    out.push_str(entry.id.to_string().as_str());
    out.push_str("\" data-root=\"");
    out.push_str(entry.root_raw.to_string().as_str());
    out.push_str("\" data-path=\"");
    html_escape_into(out, entry.path.as_str());
    out.push_str("\" data-name=\"");
    html_escape_into(out, entry.file_name.as_str());
    out.push_str("\" data-committed=\"");
    out.push_str(committed.to_string().as_str());
    out.push_str("\" data-total=\"");
    out.push_str(entry.total_bytes.to_string().as_str());
    out.push_str("\" data-sha256=\"");
    out.push_str(sha_hex.as_str());
    out.push_str("\"><strong>");
    html_escape_into(out, entry.root_label.as_str());
    out.push_str(": ");
    html_escape_into(out, entry.path.as_str());
    out.push_str("</strong> (");
    out.push_str(format_mib_label(committed).as_str());
    out.push_str(" / ");
    out.push_str(format_mib_label(entry.total_bytes).as_str());
    out.push_str(
        format!(
            ", {}/{} parts, sha256 {}…, ",
            entry.completed_segments,
            entry.total_segments(),
            short_sha
        )
        .as_str(),
    );
    html_escape_into(out, entry.updated_at.as_str());
    out.push_str(
        ") <button type=\"button\" data-action=\"resume\">resume</button> <button type=\"button\" data-action=\"forget\">forget</button> <small></small></li>",
    );
}
