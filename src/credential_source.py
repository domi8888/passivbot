"""Read exchange credentials from the fund-dashboard macOS keychain vault.

Opt-in per account in api-keys.json::

    "binance_01": {
        "exchange": "binance",
        "account_type": "portfolio_margin",
        "keychain": "passivbot-binance-01"
    }

When ``keychain`` is set the entry carries only metadata; ``key``/``secret``/
``passphrase`` are read from the sealed envelope by ``fundd/keychain.py`` in the
fund dashboard checkout. There is no plaintext fallback: if the dashboard is
not running and unlocked, loading fails.

The envelope is decrypted in this process; nothing is written to disk.
"""

from __future__ import annotations

import logging
import os
import sys
import threading
from pathlib import Path
from typing import Any, Optional

ENV_ROOT = "PASSIVBOT_FUNDD_ROOT"
DEFAULT_ROOT = Path.home() / "Documents" / "project" / "资金"

# Sealed payload field -> api-keys.json legacy field consumed by CCXTBot.
_FIELD_MAP = {
    "apiKey": "key",
    "apiSecret": "secret",
    "passphrase": "passphrase",
    "privateKey": "private_key",
    "walletAddress": "wallet_address",
}

# Fields the file must not carry once an entry is keychain-backed.
PLAINTEXT_FIELDS = (
    "key",
    "secret",
    "passphrase",
    "private_key",
    "wallet_address",
    "apiKey",
    "apiSecret",
)

_LOCK = threading.Lock()
_MODULE: Any = None
_MODULE_PATH: Optional[str] = None
_CACHE: dict[tuple[str, str], dict] = {}
_LOGGED: set[tuple[str, str]] = set()


class CredentialSourceError(RuntimeError):
    """Keychain lookup failed; callers must not fall back to the plaintext file."""


def keychain_account(user: str, entry: dict) -> Optional[str]:
    """Return the vault account name for an entry, or None when keychain is off."""
    flag = entry.get("keychain")
    if flag is None or flag is False:
        return None
    if flag is True:
        return user
    name = str(flag).strip()
    return name or user


def fundd_root() -> Path:
    raw = os.environ.get(ENV_ROOT, "").strip()
    return Path(raw).expanduser() if raw else DEFAULT_ROOT


def _load_module():
    global _MODULE, _MODULE_PATH
    root = fundd_root()
    fundd = root / "fundd"
    module_file = fundd / "keychain.py"
    if not module_file.is_file():
        raise CredentialSourceError(
            f"fund dashboard keychain module not found at {module_file}. "
            f"Point {ENV_ROOT} at the 资金 checkout."
        )
    path = str(fundd)
    with _LOCK:
        if _MODULE is not None and _MODULE_PATH == path:
            return _MODULE
        if path not in sys.path:
            sys.path.insert(0, path)
        try:
            import keychain  # noqa: PLC0415  (path-bound import)
        except Exception as exc:  # noqa: BLE001
            raise CredentialSourceError(
                f"failed to import keychain module from {fundd}: {exc}"
            ) from exc
        _MODULE = keychain
        _MODULE_PATH = path
        return _MODULE


def _normalize(name: str, payload: dict) -> dict:
    out: dict[str, Any] = {}
    for src, dst in _FIELD_MAP.items():
        value = payload.get(src)
        if value:
            out[dst] = value
    # Tolerate envelopes sealed with already-mapped field names.
    for field in ("key", "secret", "private_key", "wallet_address"):
        if not out.get(field) and payload.get(field):
            out[field] = payload[field]
    if not out.get("key") and not out.get("private_key"):
        raise CredentialSourceError(
            f"keychain account {name!r} decoded but carries no apiKey/private_key"
        )
    return out


def read_secrets(account: str) -> dict:
    """Read and decode one vault entry. Raises CredentialSourceError on failure."""
    module = _load_module()
    try:
        payload = module.read(account)
    except Exception as exc:  # noqa: BLE001  (pytest stdin guards, socket errors)
        reason = _last_error(module) or str(exc)
        raise CredentialSourceError(
            f"keychain read for {account!r} failed: {reason}"
        ) from exc
    if not payload:
        reason = _last_error(module) or "unknown reason"
        raise CredentialSourceError(
            f"keychain account {account!r} unavailable: {reason}. "
            "Open the fund dashboard and unlock it first."
        )
    if not isinstance(payload, dict):
        raise CredentialSourceError(
            f"keychain account {account!r} returned an unexpected payload"
        )
    return _normalize(account, payload)


def _last_error(module) -> str:
    try:
        return str(module.last_error() or "")
    except Exception:  # noqa: BLE001
        return ""


def keychain_secrets(user: str, entry: dict, *, source: str) -> Optional[dict]:
    """Secrets for a keychain-backed entry, or None when the entry stays file-based.

    ``source`` is the api-keys.json path; it only separates cache namespaces so
    two files may define the same user name with different vault accounts.
    """
    account = keychain_account(user, entry)
    if not account:
        return None
    cache_key = (source, f"{user}\x00{account}")
    with _LOCK:
        cached = _CACHE.get(cache_key)
    if cached is not None:
        return dict(cached)
    secrets = read_secrets(account)
    with _LOCK:
        _CACHE[cache_key] = dict(secrets)
        first = cache_key not in _LOGGED
        _LOGGED.add(cache_key)
    if first:
        logging.info(
            "[config] user %s credentials from macOS keychain account %s (fund dashboard)",
            user,
            account,
        )
        stale = plaintext_conflicts(entry)
        if stale:
            logging.warning(
                "[config] user %s is keychain-backed; ignoring plaintext %s left in %s. "
                "Delete those fields.",
                user,
                ", ".join(stale),
                source,
            )
    return dict(secrets)


def plaintext_conflicts(entry: dict) -> list[str]:
    """Plaintext credential fields still present on a keychain-backed entry."""
    return [field for field in PLAINTEXT_FIELDS if entry.get(field)]


def apply_entry_secrets(user: str, entry: dict, api_keys_path: str) -> dict:
    """Merge vault secrets into ``entry`` in place and drop the ``keychain`` marker.

    Shared by ``procedures.load_user_info`` and standalone tools that read
    api-keys.json without importing the heavier bot modules.
    """
    secrets = keychain_secrets(user, entry, source=api_keys_path)
    if secrets:
        entry.update(secrets)
    entry.pop("keychain", None)
    return entry


def reset_state() -> None:
    """Drop cached module/secrets. Tests and long-lived tools that switch env."""
    global _MODULE, _MODULE_PATH
    with _LOCK:
        _MODULE = None
        _MODULE_PATH = None
        _CACHE.clear()
        _LOGGED.clear()
    sys.modules.pop("keychain", None)
