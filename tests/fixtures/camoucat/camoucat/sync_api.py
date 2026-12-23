"""The part of Playwright's page the CLI's script uses, on one urllib session instead of a browser."""

import base64
import json
import os
import re
import time
import urllib.request


def log(line):
    with open(os.environ["CAMOUCAT_LOG"], "a") as file:
        file.write(line + "\n")


class Response:
    def __init__(self, reply, frame):
        self.url, self.status, self.frame, self.request = reply.url, reply.status, frame, self
        self.headers = {name.lower(): value for name, value in reply.headers.items()}
        self.bytes = reply.read()

    def is_navigation_request(self):
        return True

    def body(self):
        return self.bytes


class Page:
    main_frame = "main"
    url = "about:blank"
    html = ""

    def __init__(self):
        self.session = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())
        self.session.addheaders = [("User-Agent", "Mozilla/5.0 Firefox/fake")]
        self.handlers = {}

    def on(self, event, handler):
        self.handlers[event] = handler

    def open(self, url):
        try:
            return Response(self.session.open(url), self.main_frame)
        except urllib.error.HTTPError as reply:
            return Response(reply, self.main_frame)

    def goto(self, url, **_options):
        reply = self.open(url)
        self.url, self.html = reply.url, reply.body().decode()
        self.handlers["response"](reply)
        self.handlers["framenavigated"](self.main_frame)

    def wait_for_load_state(self, _state, **_options):
        pass

    def evaluate(self, script):
        if "location.href" in script:
            return json.dumps(self.url)
        if "outerHTML" in script:
            return json.dumps(self.html)
        if "new Promise(() => {})" in script:
            log("stuck")
            time.sleep(600)
        # page.fetch: the request is the JSON at the end of the call.
        url, options = json.loads(re.search(r"\(\.\.\.(\[.*\])\)\s*\)\) \?\? null\)$", script, re.S)[1])
        assert options["method"] == "GET"
        reply = self.open(url)
        encoded = base64.b64encode(reply.body()).decode()
        return json.dumps({"url": reply.url, "status": reply.status, "headers": reply.headers, "encoded": encoded})


class Camoucat:
    def __init__(self, **options):
        log(f"launch {os.getpid()} " + json.dumps(options, sort_keys=True))

    def __enter__(self):
        return self

    def new_page(self):
        return Page()

    def __exit__(self, *_error):
        log("close")
