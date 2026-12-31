#!/usr/bin/env python3
"""Audio, video, AVC, and H.264 playback and capture contract cases."""

from testpy_case_suite import run_suite

CASES = {
    "audio-clip-handoff": "audio_video_case_audio_clip_handoff",
    "audio-http-browser": "audio_video_case_audio_http_browser",
    "audio-http-prefix": "audio_video_case_audio_http_prefix",
    "audio-http-sink": "audio_video_case_audio_http_sink",
    "audio-link-tui": "audio_video_case_audio_link_tui",
    "audio-rtp-mic": "audio_video_case_audio_rtp_mic",
    "avc-decode": "audio_video_case_avc_decode_correctness",
    "avc-ring-completion": "audio_video_case_avc_ring_completion",
    "avc-source-mapping": "audio_video_case_avc_source_mapping",
    "h264-capture-lifetime": "audio_video_case_h264_capture_lifetime",
    "h264-capture-timing": "audio_video_case_h264_capture_timing",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
