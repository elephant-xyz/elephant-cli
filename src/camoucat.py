# One disposable Camoucat session for src/camoucat.rs. No port, no profile: it talks over stdio only.
# Request line on stdin: [method, argument, timeout in ms]. Reply line: {"result": ...} or {"error": ...}.
# {"event": ...} lines come before the reply they were seen in.
import base64
import json
import os
import queue
import signal
import sys
import threading
import time

# Keep stdout for replies. Whatever Camoucat prints goes to stderr.
replies = os.fdopen(os.dup(1), "w", encoding="utf-8")
os.dup2(2, 1)
requests = queue.Queue()


def read():
    for line in sys.stdin.buffer:
        requests.put(json.loads(line))
    # End of input: the CLI is done with the session, or died. Whatever is still busy after the grace period goes.
    requests.put(None)
    time.sleep(5)
    os.killpg(0, signal.SIGKILL)


def send(**message):
    replies.write(json.dumps(message, allow_nan=False) + "\n")
    replies.flush()


class Session:
    def __init__(self, page):
        self.page = page
        self.document = None
        self.replacing = False
        self.sockets = 0
        page.on("response", self.on_response)
        page.on("framenavigated", self.on_commit)
        page.on("websocket", self.on_socket)

    def on_response(self, response):
        if response.request.is_navigation_request() and response.frame == self.page.main_frame:
            self.document = response
            self.replacing = True

    def on_commit(self, frame):
        # Fragment and history changes commit without a response and keep the document's sockets.
        if frame == self.page.main_frame and self.replacing:
            self.replacing = False
            send(event={"method": "reset"})

    def on_socket(self, socket):
        self.sockets += 1
        key = str(self.sockets)

        def note(kind, **params):
            send(event={"method": "Network.webSocket" + kind, "params": {"requestId": key, **params}})

        def frame(kind):
            # Text frames only, as over CDP.
            return lambda data: isinstance(data, str) and note(kind, response={"opcode": 1, "payloadData": data})

        note("Created", url=socket.url)
        socket.on("framereceived", frame("FrameReceived"))
        socket.on("framesent", frame("FrameSent"))

    def goto(self, url, timeout):
        until = time.monotonic() + timeout / 1000
        self.document = None
        try:
            self.page.goto(url, wait_until="commit", timeout=timeout)
            # A rate limit ends the workflow: subresources can stall long after it.
            if self.document and self.document.status != 429:
                self.page.wait_for_load_state("load", timeout=max(1, (until - time.monotonic()) * 1000))
        except Exception:
            # An empty response can fail the navigation after its headers arrived.
            if not self.document or not (self.document.status >= 400 or self.document.status in (204, 205)):
                raise
        document = self.document
        if not document:
            return None
        reply = {"url": document.url, "status": document.status, "headers": document.headers}
        if document.status in (204, 205):
            reply["encoded"] = ""
        elif document.status != 429:
            try:
                reply["encoded"] = base64.b64encode(document.body()).decode()
            except Exception as error:
                reply["bodyError"] = str(error)
        return reply

    def evaluate(self, expression, _timeout):
        # mw: the page's own JavaScript world, as over CDP. JSON text gives the ordinary values BiDi gives (attached.rs).
        return json.loads(self.page.evaluate("mw:async () => JSON.stringify((await (" + expression + "\n)) ?? null)"))

    def frames(self, _argument, _timeout):
        # Playwright delivers events only while a call is running.
        self.page.wait_for_timeout(1)

    def screenshot(self, _argument, timeout):
        return base64.b64encode(self.page.screenshot(type="png", timeout=timeout)).decode()


def main(proxy):
    from camoucat import DefaultAddons
    from camoucat.pkgman import camoucat_path
    from camoucat.sync_api import Camoucat

    camoucat_path(download_if_missing=False)
    options = {}
    if proxy:
        # Names resolve at the proxy, and WebRTC cannot go around it.
        options = {"proxy": {"server": proxy}, "proxy_dns": "exit", "block_webrtc": True}
    with Camoucat(
        headless=True,
        persistent_context=False,
        main_world_eval=True,
        geoip=False,
        telemetry=False,
        exclude_addons=[DefaultAddons.UBO],
        **options,
    ) as browser:
        session = Session(browser.new_page())
        send(result=None)
        for method, argument, timeout in iter(requests.get, None):
            try:
                send(result=getattr(session, method)(argument, timeout))
            except Exception as error:
                send(error=str(error) or type(error).__name__)


threading.Thread(target=read, daemon=True).start()
try:
    main(*sys.argv[1:] or [None])
except Exception as error:
    send(error=f"{type(error).__name__}: {error}")
    sys.exit(1)
