import argparse
import asyncio
import statistics
import ssl
import time
from urllib.parse import urlparse

from aioquic.asyncio import connect
from aioquic.asyncio.protocol import QuicConnectionProtocol
from aioquic.h3.connection import H3_ALPN, H3Connection
from aioquic.h3.events import DataReceived, HeadersReceived
from aioquic.quic.configuration import QuicConfiguration
from aioquic.quic.events import QuicEvent


class Client(QuicConnectionProtocol):
    def __init__(self, quic, stream_handler=None):
        super().__init__(quic, stream_handler)
        self.http = H3Connection(self._quic)
        self.events = {}
        self.waiters = {}

    def quic_event_received(self, event: QuicEvent):
        for http_event in self.http.handle_event(event):
            if isinstance(http_event, (HeadersReceived, DataReceived)):
                self.events.setdefault(http_event.stream_id, []).append(http_event)
                waiter = self.waiters.get(http_event.stream_id)
                if http_event.end_stream and waiter and not waiter.done():
                    waiter.set_result(None)

    async def get(self, authority):
        stream_id = self.http._quic.get_next_available_stream_id()
        self.http.send_headers(
            stream_id,
            [(b":method", b"GET"), (b":scheme", b"https"),
             (b":authority", authority.encode()), (b":path", b"/health")],
            end_stream=True,
        )
        waiter = asyncio.get_running_loop().create_future()
        self.waiters[stream_id] = waiter
        await waiter
        events = self.events.pop(stream_id)
        self.waiters.pop(stream_id)
        headers = events[0]
        status = int(dict(headers.headers)[b":status"])
        body = b"".join(event.data for event in events if isinstance(event, DataReceived))
        if status != 200 or body != b"ok":
            raise RuntimeError(f"unexpected response: {status} {body!r}")


async def worker(url, port, duration, latencies, errors, counter):
    configuration = QuicConfiguration(is_client=True, alpn_protocols=H3_ALPN)
    configuration.verify_mode = ssl.CERT_NONE
    async with connect(url, port, configuration=configuration, create_protocol=Client, wait_connected=True) as client:
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            started = time.perf_counter()
            try:
                await asyncio.wait_for(client.get(f"{url}:{port}"), timeout=5)
            except Exception:
                errors[0] += 1
            else:
                counter[0] += 1
                latencies.append((time.perf_counter() - started) * 1000)


async def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("url")
    parser.add_argument("--vus", type=int, default=10)
    parser.add_argument("--duration", type=float, default=10)
    args = parser.parse_args()
    parsed = urlparse(args.url)
    latencies, errors, counter = [], [0], [0]
    started = time.monotonic()
    await asyncio.wait_for(asyncio.gather(*[
        worker(parsed.hostname, parsed.port or 443, args.duration, latencies, errors, counter)
        for _ in range(args.vus)
    ]), timeout=args.duration + 20)
    elapsed = time.monotonic() - started
    latencies.sort()
    total = counter[0] + errors[0]
    percentile = lambda p: latencies[min(len(latencies) - 1, int(len(latencies) * p))] if latencies else 0
    print(f"http_req_duration......: avg={statistics.mean(latencies) if latencies else 0:.2f}ms "
          f"p(50)={percentile(.5):.2f}ms p(90)={percentile(.9):.2f}ms "
          f"p(95)={percentile(.95):.2f}ms p(99)={percentile(.99):.2f}ms")
    print(f"http_req_failed........: {100 * errors[0] / max(total, 1):.2f}%")
    print(f"http_reqs..............: {total} {total / elapsed:.2f}/s")


if __name__ == "__main__":
    asyncio.run(main())
