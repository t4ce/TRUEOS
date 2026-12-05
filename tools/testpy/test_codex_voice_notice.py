#!/usr/bin/env python3
"""Exercise the production Codex wake-paper admission and presentation timer."""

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
    assert!(admission.request_voice());
    assert!(!admission.request_voice());
    assert!(matches!(admission.pending.take(), Some(OpenRequest::Voice)));

    admission.occupied = true;
    assert!(!admission.request_voice());
    assert!(admission.pending.is_none());

    admission.occupied = false;
    assert!(admission.request_voice());
}

#[test]
fn wake_leaves_the_pending_attachment_request_intact() {
    let mut admission = PromptAdmission {
        pending: Some(OpenRequest::Attachments(AttachmentRequest)),
        ..PromptAdmission::default()
    };

    assert!(!admission.request_voice());
    assert!(matches!(admission.pending, Some(OpenRequest::Attachments(_))));
}

#[test]
fn late_presentation_still_gets_the_full_three_seconds() {
    let start = Instant::now();
    let presented = start + Duration::from_millis(2_900);
    let mut notice = VoiceNotice::AwaitingPresentation(start + Duration::from_secs(5));

    assert!(!notice.should_close(presented, false));
    assert!(!notice.should_close(presented, true));
    assert!(!notice.should_close(presented + Duration::from_millis(2_999), true));
    assert!(notice.should_close(presented + Duration::from_secs(3), false));
}

#[test]
fn a_notice_that_never_reaches_scanout_has_a_deadline() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let mut notice = VoiceNotice::AwaitingPresentation(deadline);

    assert!(!notice.should_close(deadline - Duration::from_millis(1), false));
    assert!(notice.should_close(deadline, false));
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
