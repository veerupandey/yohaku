"""Send a request to the current run's granted browser tab."""

import json
import os
import socket
import sys


def main():
    if len(sys.argv) > 2:
        raise ValueError("Usage: browser_client.py [JSON request]")
    request = json.loads(sys.argv[1]) if len(sys.argv) == 2 else {"operation": "observe"}
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as browser:
        browser.settimeout(12)
        browser.connect(os.environ["YOHAKU_BROWSER_SOCKET"])
        browser.sendall((json.dumps(request) + "\n").encode())
        with browser.makefile("rb") as stream:
            reply = json.loads(stream.readline(64 * 1024 + 1))
    print(json.dumps(reply))
    return 0 if reply["status"] == "ok" else 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, KeyError) as error:
        print(f"Browser request failed: {error}", file=sys.stderr)
        raise SystemExit(1) from None
