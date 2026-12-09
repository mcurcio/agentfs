#!/usr/bin/env python3
"""An OTLP/HTTP metrics sink for ci/e2e-hermes-kind.sh csi-home.

The volume's hosts export their metrics here as OTLP over HTTP with JSON
(values.yaml's OTEL_* variables). Every data point received is kept, and
GET /points?name=<metric> answers them as a JSON list of
{"value", "resource", "attributes"}, each attribute set a flat map of
string values. GET /health answers 200.

    python3 otlp_sink.py <port>
"""

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

POINTS = []
LOCK = threading.Lock()


def flat(attributes):
    """OTLP's [{key, value: {stringValue|intValue|...}}] as {key: str}."""
    out = {}
    for attribute in attributes or []:
        value = attribute.get("value") or {}
        out[attribute.get("key")] = str(next(iter(value.values()), ""))
    return out


def number(point):
    """A number data point's value: asInt (a string in OTLP/JSON) or asDouble."""
    if "asInt" in point:
        return int(point["asInt"])
    return float(point.get("asDouble", 0))


def keep(body):
    for resource_metrics in body.get("resourceMetrics", []):
        resource = flat((resource_metrics.get("resource") or {}).get("attributes"))
        for scope in resource_metrics.get("scopeMetrics", []):
            for metric in scope.get("metrics", []):
                data = metric.get("sum") or metric.get("gauge") or {}
                for point in data.get("dataPoints", []):
                    with LOCK:
                        POINTS.append(
                            {
                                "name": metric.get("name"),
                                "value": number(point),
                                "resource": resource,
                                "attributes": flat(point.get("attributes")),
                            }
                        )


class Handler(BaseHTTPRequestHandler):
    def answer(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        try:
            keep(json.loads(self.rfile.read(length) or b"{}"))
        except (ValueError, TypeError, AttributeError) as e:
            print(f"otlp-sink: a body that is not OTLP/JSON: {e}", flush=True)
            self.answer(400, {})
            return
        self.answer(200, {})

    def do_GET(self):
        url = urlparse(self.path)
        if url.path == "/health":
            self.answer(200, {})
        elif url.path == "/points":
            name = (parse_qs(url.query).get("name") or [""])[0]
            with LOCK:
                found = [p for p in POINTS if p["name"] == name]
            self.answer(200, found)
        else:
            self.answer(404, {})

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    port = int(sys.argv[1])
    print(f"otlp-sink: serving on :{port}", flush=True)
    ThreadingHTTPServer(("", port), Handler).serve_forever()
