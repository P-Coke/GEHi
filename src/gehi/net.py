from __future__ import annotations

from curl_cffi import CurlHttpVersion, CurlOpt, requests as curl_requests


def build_curl_session(
    *,
    proxy_url: str,
    timeout_seconds: int,
    http_protocol: str,
    total_parallelism: int,
):
    curl_options = {
        CurlOpt.MAXCONNECTS: max(32, int(total_parallelism)),
        CurlOpt.MAXAGE_CONN: 3600,
        CurlOpt.TCP_KEEPALIVE: 1,
        CurlOpt.TCP_KEEPIDLE: 60,
        CurlOpt.TCP_KEEPINTVL: 30,
    }
    protocol = str(http_protocol).lower()
    if protocol in {"h1", "http1", "http1.1"}:
        http_version = CurlHttpVersion.V1_1
    else:
        http_version = CurlHttpVersion.V2_0
    kwargs = {
        "timeout": int(timeout_seconds),
        "headers": {},
        "impersonate": "chrome",
        "http_version": http_version,
        "curl_options": curl_options,
    }
    if str(proxy_url or "").strip():
        kwargs["proxies"] = {"http": str(proxy_url), "https": str(proxy_url)}
    return curl_requests.Session(**kwargs)
