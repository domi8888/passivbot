"""Read exchange credentials from a keychain vault or process environment.

Two opt-in credential sources per account in api-keys.json::

    "binance_01": {
        "exchange": "binance",
        "account_type": "portfolio_margin",
        "keychain": "passivbot-binance-01"
    }

    "binance_02": {
        "exchange": "binance",
        "account_type": "portfolio_margin",
        "envPrefix": "PB_BINANCE_02"
    }

When ``keychain`` is set the entry carries only metadata; ``key``/``secret``/
``passphrase`` are read from the sealed envelope by ``fundd/keychain.py`` in the
fund dashboard checkout (macOS). When ``envPrefix`` is set they are read from
``<prefix>_KEY`` / ``<prefix>_SECRET`` (and optional ``<prefix>_PASSPHRASE``) in
the process environment (Linux/systemd, ``EnvironmentFile``). The two markers are
mutually exclusive. There is no plaintext fallback: if the vault is locked or a
required variable is missing, loading fails.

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
ENV_PREFIX_FIELD = "envPrefix"
ENV_SUFFIXES = (
    ("KEY", "key", True),
    ("SECRET", "secret", True),
    ("PASSPHRASE", "passphrase", False),
)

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


def env_prefix(entry: dict) -> Optional[str]:
    """Return the env variable prefix for an entry, or None when env sourcing is off."""
    flag = entry.get(ENV_PREFIX_FIELD)
    if flag is None or flag is False:
        return None
    if not isinstance(flag, str) or not flag.strip():
        raise CredentialSourceError(
            f"{ENV_PREFIX_FIELD} must be a non-empty string, got {flag!r}"
        )
    return flag.strip()


def env_var_names(prefix: str) -> dict[str, str]:
    return {suffix: f"{prefix}_{suffix}" for suffix, _field, _required in ENV_SUFFIXES}


def read_env_secrets(user: str, prefix: str) -> dict:
    """Read secrets from ``<prefix>_KEY`` / ``<prefix>_SECRET`` env variables."""
    names = env_var_names(prefix)
    missing = [
        names[suffix]
        for suffix, _field, required in ENV_SUFFIXES
        if required and not os.environ.get(names[suffix], "").strip()
    ]
    if missing:
        raise CredentialSourceError(
            f"environment credentials for user {user!r} (prefix {prefix!r}) missing: "
            + ", ".join(missing)
        )
    out: dict[str, str] = {}
    for suffix, field, required in ENV_SUFFIXES:
        value = os.environ.get(names[suffix], "")
        if not value.strip():
            continue
        out[field] = value
    if not out.get("key") or not out.get("secret"):
        raise CredentialSourceError(
            f"environment credentials for user {user!r} (prefix {prefix!r}) carry no key/secret"
        )
    return out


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
    """Plaintext credential fields still present on a sourced entry."""
    return [field for field in PLAINTEXT_FIELDS if entry.get(field)]


def env_secrets(user: str, entry: dict, *, source: str) -> Optional[dict]:
    """Secrets for an env-backed entry, or None when env sourcing is off.

    Read fresh from the process environment on every call (cheap, and avoids a
    stale cache when tests or wrappers change variables).
    """
    prefix = env_prefix(entry)
    if not prefix:
        return None
    if keychain_account(user, entry):
        raise CredentialSourceError(
            f"user {user!r} sets both keychain and {ENV_PREFIX_FIELD}; pick one credential source"
        )
    secrets = read_env_secrets(user, prefix)
    cache_key = (source, f"{user}\x00env:{prefix}")
    with _LOCK:
        first = cache_key not in _LOGGED
        _LOGGED.add(cache_key)
    if first:
        logging.info(
            "[config] user %s credentials from environment variables with prefix %s",
            user,
            prefix,
        )
        stale = plaintext_conflicts(entry)
        if stale:
            logging.warning(
                "[config] user %s is env-backed; ignoring plaintext %s left in %s. "
                "Delete those fields.",
                user,
                ", ".join(stale),
                source,
            )
    return dict(secrets)


def apply_entry_secrets(user: str, entry: dict, api_keys_path: str) -> dict:
    """Merge sourced secrets into ``entry`` in place and drop source markers.

    Shared by ``procedures.load_user_info`` and standalone tools that read
    api-keys.json without importing the heavier bot modules.
    """
    secrets = env_secrets(user, entry, source=api_keys_path)
    if secrets is None:
        secrets = keychain_secrets(user, entry, source=api_keys_path)
    if secrets:
        entry.update(secrets)
    entry.pop("keychain", None)
    entry.pop(ENV_PREFIX_FIELD, None)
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
