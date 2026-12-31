#!/usr/bin/env python3
"""Exercise activation Paper admission and its scanout-based timer."""

from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
PROMPT = ROOT / "src/ui4/codex_prompt.rs"


def item(source: str, declaration: str) -> str:
    """Keep the complete production item, including all its method bodies."""
    start = source.index(f"\n{declaration}") + 1
    end = source.index("\n}", start) + len("\n}")
    return source[start:end]


TESTS = r"""
#[test]
fn wake_is_admitted_once_while_pending_and_ignored_while_occupied() {
    let mut admission = PromptAdmission::default();
    assert!(admission.request_voice(Some(11)));
    assert!(!admission.request_voice(Some(12)));
    assert!(matches!(admission.pending.take(), Some(OpenRequest::Voice { occurred_at: Some(11) })));

    admission.occupied = true;
    assert!(!admission.request_voice(None));
    assert!(admission.pending.is_none());

    admission.occupied = false;
    assert!(admission.request_voice(None));
}

#[test]
fn wake_leaves_the_pending_attachment_request_intact() {
    let mut admission = PromptAdmission {
        pending: Some(OpenRequest::Attachments(AttachmentRequest)),
        ..PromptAdmission::default()
    };

    assert!(!admission.request_voice(None));
    assert!(matches!(admission.pending, Some(OpenRequest::Attachments(_))));
}

#[test]
fn delayed_poll_uses_the_display_acknowledgement_as_its_start() {
    let start = Instant::now();
    let presented = start + Duration::from_millis(2_900);
    let mut notice = VoiceNotice::AwaitingPresentation(start + Duration::from_secs(5));

    assert!(!notice.should_close(presented, None));
    assert!(!notice.should_close(presented + Duration::from_millis(16), Some(presented)));
    assert_eq!(notice.deadline(), presented + Duration::from_secs(3));
    assert!(!notice.should_close(presented + Duration::from_millis(2_999), Some(presented + Duration::from_secs(2))));
    assert!(notice.should_close(presented + Duration::from_secs(3), None));
}

#[test]
fn a_notice_that_never_reaches_scanout_has_a_deadline() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let mut notice = VoiceNotice::AwaitingPresentation(deadline);

    assert!(!notice.should_close(deadline - Duration::from_millis(1), None));
    assert!(notice.should_close(deadline, None));
}

#[test]
fn notice_request_runs_without_a_codex_or_compositor_dependency() {
    assert!(request_voice_notice());
    assert!(!request_voice_notice());
    let mut admission = ADMISSION.lock();
    assert!(matches!(admission.pending.take(), Some(OpenRequest::Voice { occurred_at: Some(42) })));
}
"""


def main():
    source = PROMPT.read_text()
    production = "\n".join(
        item(source, declaration)
        for declaration in (
            "enum OpenRequest",
            "#[derive(Default)]\nstruct PromptAdmission",
            "impl PromptAdmission",
            "enum VoiceNotice",
            "impl VoiceNotice",
            "pub(crate) fn request_voice_notice() -> bool",
        )
    )
    constants = "\n".join(
        line for line in source.splitlines() if line.startswith("const VOICE_")
    )
    harness = "\n".join(
        (
            "#![allow(dead_code)]",
            "use std::time::{Duration, Instant};",
            "struct AttachmentRequest;",
            "mod chronos { pub fn best_effort_unix_time_seconds() -> Option<u64> { Some(42) } }",
            "struct AdmissionLock(std::sync::Mutex<PromptAdmission>);",
            "impl AdmissionLock { fn lock(&self) -> std::sync::MutexGuard<'_, PromptAdmission> { self.0.lock().unwrap() } }",
            "static ADMISSION: AdmissionLock = AdmissionLock(std::sync::Mutex::new(PromptAdmission { pending: None, occupied: false }));",
            "struct Signal; impl Signal { fn signal(&self, _: ()) {} } static OPEN_SIGNAL: Signal = Signal;",
            constants,
            production,
            TESTS,
        )
    )
    with tempfile.TemporaryDirectory(prefix="trueos-codex-voice-notice-") as temp:
        directory = Path(temp)
        fixture = directory / "notice.rs"
        binary = directory / "notice"
        fixture.write_text(harness)
        subprocess.run(
            ["rustc", "--edition=2024", "--test", str(fixture), "-o", str(binary)],
            cwd=ROOT,
            check=True,
        )
        subprocess.run([str(binary)], check=True)


if __name__ == "__main__":
    main()
