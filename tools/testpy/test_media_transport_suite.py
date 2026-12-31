#!/usr/bin/env python3
"""HTTP range, redirect, MP4, and image transport contract cases."""

from testpy_case_suite import run_suite

CASES = {
    "bounded-fetch": "media_case_bounded_fetch",
    "fetch-final-url": "media_case_fetch_final_url",
    "https-redirects": "media_case_media_https_redirects",
    "range-client": "media_case_media_range_client",
    "http-mp4-prefetch": "media_case_http_mp4_prefetch",
    "http-mp4-streaming": "media_case_http_mp4_streaming",
    "local-mp4-streaming": "media_case_local_mp4_streaming",
    "hls-single-file-mp4": "media_case_hls_single_file_mp4",
    "image-https-retry": "media_case_image_https_retry",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
