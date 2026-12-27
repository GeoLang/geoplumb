# usage: stac_scenes.py <directory> <port file>
# serves <directory>/<name>/items.json, a list of stac items with asset hrefs relative to the directory, as the stac api
# http://127.0.0.1:<port>/<name>, and the files by byte range, on a free port written to the port file
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

root = Path(sys.argv[1]).resolve()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, status, body, headers):
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        url = urlsplit(self.path)
        name, _, last = url.path.strip("/").rpartition("/")
        if last == "search":
            return self.search(name, parse_qs(url.query))
        file = root / url.path.lstrip("/")
        if ".." in file.parts or not file.is_file():
            return self.answer(404, b"", {})
        content = file.read_bytes()
        wanted = self.headers.get("Range")
        if wanted is None:
            return self.answer(200, content, {"Accept-Ranges": "bytes"})
        first, last = wanted.removeprefix("bytes=").split("-")
        first, last = int(first), min(int(last or len(content) - 1), len(content) - 1)
        span = {"Content-Range": f"bytes {first}-{last}/{len(content)}", "Accept-Ranges": "bytes"}
        self.answer(206, content[first : last + 1], span)

    do_HEAD = do_GET

    def search(self, name, query):
        west, south, east, north = map(float, query["bbox"][0].split(","))
        start, end = query["datetime"][0].split("/") if "datetime" in query else ("", "~")
        # rfc 3339 utc strings of one precision sort by time
        found = []
        for item in json.loads((root / name / "items.json").read_text()):
            box = item["bbox"]
            if box[0] > east or box[2] < west or box[1] > north or box[3] < south:
                continue
            if not start[:19] <= item["properties"]["datetime"][:19] <= end[:19]:
                continue
            for asset in item["assets"].values():
                asset["href"] = f"http://{self.headers['Host']}/{asset['href']}"
            found.append(item)
        body = json.dumps({"type": "FeatureCollection", "features": found}).encode()
        self.answer(200, body, {"Content-Type": "application/geo+json"})


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
Path(sys.argv[2]).write_text(str(server.server_port))
server.serve_forever()
