"""Scripted provider faults for model-free adapter and runner tests."""
from dataclasses import dataclass
import socket


@dataclass(frozen=True)
class ProviderFault:
    stage: str
    error: type = None
    status: int = 200


PROVIDER_FAULTS = {
    "dns_failure": ProviderFault("request", socket.gaierror),
    "connection_reset": ProviderFault("getresponse", ConnectionResetError),
    "stalled_final": ProviderFault("read", TimeoutError),
    "rate_limit": ProviderFault("getresponse", status=429),
}
