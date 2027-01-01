#!/usr/bin/env python3
"""Drain rig logs across restarts without emitting a traceback per retry."""

from datetime import datetime
import errno
import socket
import sys
import time


STATUS_INTERVAL_SECONDS = 15.0
WAITING_DETAIL = "disconnects and timeouts are expected during a restart; log drain is still running and reconnecting"


def configure_stream(stream):
    # A rig reset can leave a receive-only host connection ESTABLISHED
    # indefinitely. Probe quiet peers so the drain can reconnect and append
    # to the same capture after a missing FIN/RST. Healthy quiet streams
    # stay connected; inactivity alone is not a reason to rotate captures.
    stream.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
    stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPIDLE, 15)
    stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPINTVL, 5)
    stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_KEEPCNT, 3)
    stream.settimeout(None)


def pump_stream(stream, output, disconnect_reason=None):
    while True:
        try:
            data = stream.recv(64 * 1024)
        except OSError as error:
            if disconnect_reason is None:
                raise
            return disconnect_reason(error)
        if not data:
            return "peer_closed"
        output.write(data)
        output.flush()


def copy_stream(host, port, output):
    with socket.create_connection((host, port), timeout=1.0) as stream:
        configure_stream(stream)
        pump_stream(stream, output)


def connection_failure(error):
    if isinstance(error, TimeoutError):
        return "timeout"
    if isinstance(error, ConnectionRefusedError):
        return "refused"
    if isinstance(error, socket.gaierror):
        return "dns"
    return {
        errno.ENETUNREACH: "network_unreachable",
        errno.EHOSTUNREACH: "host_unreachable",
    }.get(error.errno, "connection_error")


def local_timestamp():
    return datetime.now().astimezone().isoformat(timespec="seconds")


def waiting_record(run_id, host, port, attempt, reason, retry_delay, at):
    return (
        f"trueos baremetal log drain: run_id={run_id} state=waiting target={host}:{port} "
        f"connect_attempt={attempt} reason={reason} detail=\"{WAITING_DETAIL}\" "
        f"retry_seconds={retry_delay} at={at}"
    )


def connected_record(run_id, host, port, attempt, at):
    return (
        f"trueos baremetal log drain: run_id={run_id} state=connected target={host}:{port} "
        f"connect_attempt={attempt} at={at}"
    )


def drain_forever(
    host,
    port,
    output,
    run_id,
    retry_delay,
    *,
    status_interval=STATUS_INTERVAL_SECONDS,
    connect=socket.create_connection,
    monotonic=time.monotonic,
    sleep=time.sleep,
    timestamp=local_timestamp,
):
    attempt = 0
    waiting_on_row = False
    next_refresh = 0.0

    def refresh_waiting(attempt, reason, now):
        nonlocal next_refresh
        output.write(b"\r")
        output.write(
            waiting_record(
                run_id, host, port, attempt, reason, retry_delay, timestamp()
            ).encode()
        )
        output.flush()
        next_refresh = now + status_interval

    def wait_before_retry(attempt, reason):
        deadline = monotonic() + retry_delay
        while True:
            now = monotonic()
            if now >= next_refresh:
                refresh_waiting(attempt, reason, now)
            remaining = deadline - now
            if remaining <= 0:
                return
            sleep(min(remaining, next_refresh - now))

    while True:
        attempt += 1
        try:
            stream = connect((host, port), timeout=1.0)
            try:
                configure_stream(stream)
            except OSError:
                stream.close()
                raise
        except OSError as error:
            now = monotonic()
            reason = connection_failure(error)
            if not waiting_on_row or now >= next_refresh:
                if waiting_on_row:
                    output.write(b"\r")
                else:
                    waiting_on_row = True
                output.write(
                    waiting_record(
                        run_id,
                        host,
                        port,
                        attempt,
                        reason,
                        retry_delay,
                        timestamp(),
                    ).encode()
                )
                output.flush()
                next_refresh = now + status_interval
            wait_before_retry(attempt, reason)
            continue

        if waiting_on_row:
            output.write(b"\n")
            waiting_on_row = False
        output.write(
            (connected_record(run_id, host, port, attempt, timestamp()) + "\n").encode()
        )
        output.flush()
        with stream:
            reason = pump_stream(stream, output, connection_failure)

        now = monotonic()
        output.write(
            waiting_record(
                run_id, host, port, attempt, reason, retry_delay, timestamp()
            ).encode()
        )
        output.flush()
        waiting_on_row = True
        next_refresh = now + status_interval
        wait_before_retry(attempt, reason)


if __name__ == "__main__":
    if len(sys.argv) == 3:
        copy_stream(sys.argv[1], int(sys.argv[2]), sys.stdout.buffer)
    elif len(sys.argv) == 6 and sys.argv[1] == "--collect":
        drain_forever(
            sys.argv[4],
            int(sys.argv[5]),
            sys.stdout.buffer,
            sys.argv[2],
            int(sys.argv[3]),
        )
    else:
        raise SystemExit(
            "usage: baremetal-log-reader.py HOST PORT\n"
            "       baremetal-log-reader.py --collect RUN_ID RETRY_SECONDS HOST PORT"
        )
