#!/usr/bin/env python3
"""TCP proxy that drops an idle OpenVPN connection after N seconds.

Used by the reconnect smoke to emulate mobile networks/middleboxes that close
an idle TCP transport. A healthy client sends keepalives well inside the idle
window; without them the proxy forces a reconnect loop.
"""
import argparse
import socket
import threading
import time


def pipe(src, dst, state, lock):
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            with lock:
                state["last"] = time.monotonic()
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def handle(client, target_host, target_port, idle_timeout):
    try:
        upstream = socket.create_connection((target_host, target_port), timeout=5)
    except OSError:
        client.close()
        return
    state = {"last": time.monotonic()}
    lock = threading.Lock()
    workers = [
        threading.Thread(target=pipe, args=(client, upstream, state, lock), daemon=True),
        threading.Thread(target=pipe, args=(upstream, client, state, lock), daemon=True),
    ]
    for worker in workers:
        worker.start()
    try:
        while True:
            time.sleep(0.1)
            with lock:
                last = state["last"]
            if time.monotonic() - last >= idle_timeout:
                break
            if not any(worker.is_alive() for worker in workers):
                break
    finally:
        for sock in (client, upstream):
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass
        for worker in workers:
            worker.join(timeout=0.5)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--listen-port", type=int, default=443)
    parser.add_argument("--target-host", default="127.0.0.1")
    parser.add_argument("--target-port", type=int, default=4443)
    parser.add_argument("--idle-timeout", type=float, default=4.0)
    args = parser.parse_args()

    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("0.0.0.0", args.listen_port))
    listener.listen(16)
    print(
        f"idle proxy 0.0.0.0:{args.listen_port} -> "
        f"{args.target_host}:{args.target_port} idle={args.idle_timeout}s",
        flush=True,
    )
    while True:
        client, _ = listener.accept()
        threading.Thread(
            target=handle,
            args=(client, args.target_host, args.target_port, args.idle_timeout),
            daemon=True,
        ).start()


if __name__ == "__main__":
    main()
