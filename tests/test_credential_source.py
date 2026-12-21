"""api-keys.json entries marked ``keychain`` read secrets from the fund vault."""

import json
import sys
from pathlib import Path

import pytest

import credential_source
import procedures

FAKE_MODULE = '''
import json
import os

_HERE = os.path.dirname(os.path.abspath(__file__))


def _state():
    with open(os.path.join(_HERE, "state.json"), "r", encoding="utf-8") as fh:
        return json.load(fh)


def read(account):
    state = _state()
    if state.get("mode") == "raise":
        raise OSError(state.get("exc", "boom"))
    with open(os.path.join(_HERE, "calls.txt"), "a", encoding="utf-8") as fh:
        fh.write(account + "\\n")
    return state.get("accounts", {}).get(account)


def last_error():
    return _state().get("error", "")
'''


@pytest.fixture
def vault(tmp_path, monkeypatch):
    root = tmp_path / "资金"
    fundd = root / "fundd"
    fundd.mkdir(parents=True)
    (fundd / "keychain.py").write_text(FAKE_MODULE, encoding="utf-8")
    monkeypatch.setenv(credential_source.ENV_ROOT, str(root))
    credential_source.reset_state()
    yield tmp_path
    credential_source.reset_state()
    sys.modules.pop("keychain", None)


def _set_state(root: Path, **state) -> None:
    (root / "资金" / "fundd" / "state.json").write_text(
        json.dumps(state), encoding="utf-8"
    )


def _write_keys(root: Path, entry: dict, user: str = "binance_01") -> Path:
    path = root / "api-keys.json"
    path.write_text(json.dumps({user: entry}), encoding="utf-8")
    return path


def test_keychain_account_flag_shapes():
    assert credential_source.keychain_account("u", {}) is None
    assert credential_source.keychain_account("u", {"keychain": False}) is None
    assert credential_source.keychain_account("u", {"keychain": True}) == "u"
    assert credential_source.keychain_account("u", {"keychain": " vault-a "}) == "vault-a"
    assert credential_source.keychain_account("u", {"keychain": ""}) == "u"


def test_metadata_plus_vault_secrets(vault, caplog):
    _set_state(
        vault,
        mode="ok",
        accounts={
            "passivbot-binance-01": {
                "apiKey": "vault-key",
                "apiSecret": "vault-secret",
                "passphrase": "",
            }
        },
    )
    path = _write_keys(
        vault,
        {
            "exchange": "binance",
            "account_type": "portfolio_margin",
            "quote": "USDC",
            "keychain": "passivbot-binance-01",
        },
    )

    with caplog.at_level("INFO"):
        info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "vault-key"
    assert info["secret"] == "vault-secret"
    assert info["exchange"] == "binance"
    assert info["account_type"] == "portfolio_margin"
    assert info["quote"] == "USDC"
    assert "keychain" not in info
    assert "credentials from macOS keychain account passivbot-binance-01" in caplog.text


def test_stale_plaintext_is_ignored_and_warned(vault, caplog):
    _set_state(
        vault,
        mode="ok",
        accounts={"acct": {"apiKey": "vault-key", "apiSecret": "vault-secret"}},
    )
    path = _write_keys(
        vault,
        {
            "exchange": "binance",
            "key": "file-key",
            "secret": "file-secret",
            "keychain": "acct",
        },
    )

    with caplog.at_level("INFO"):
        info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "vault-key"
    assert info["secret"] == "vault-secret"
    assert "ignoring plaintext key, secret" in caplog.text


def test_plaintext_entry_does_not_touch_the_vault(vault, monkeypatch):
    monkeypatch.delenv(credential_source.ENV_ROOT)
    credential_source.reset_state()
    path = _write_keys(
        vault, {"exchange": "binance", "key": "file-key", "secret": "file-secret"}
    )

    info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "file-key"
    assert info["secret"] == "file-secret"


def test_missing_vault_entry_raises_without_plaintext_fallback(vault):
    _set_state(vault, mode="ok", accounts={}, error="未找到钥匙串条目 acct")
    path = _write_keys(
        vault,
        {"exchange": "binance", "key": "file-key", "secret": "file-secret", "keychain": "acct"},
    )

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    message = str(excinfo.value)
    assert "未找到钥匙串条目 acct" in message
    assert "Open the fund dashboard" in message
    assert "file-key" not in message


def test_denied_touch_id_surfaces_reason(vault):
    _set_state(vault, mode="ok", accounts={}, error="没有通过指纹或登录密码")
    path = _write_keys(vault, {"exchange": "binance", "keychain": "acct"})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "没有通过指纹或登录密码" in str(excinfo.value)


def test_module_errors_are_wrapped(vault):
    _set_state(vault, mode="raise", exc="pytest: reading from stdin")
    path = _write_keys(vault, {"exchange": "binance", "keychain": "acct"})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "pytest: reading from stdin" in str(excinfo.value)


def test_missing_fundd_checkout_reports_path(tmp_path, monkeypatch):
    monkeypatch.setenv(credential_source.ENV_ROOT, str(tmp_path / "missing"))
    credential_source.reset_state()
    path = _write_keys(tmp_path, {"exchange": "binance", "keychain": "acct"})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "keychain module not found" in str(excinfo.value)
    assert credential_source.ENV_ROOT in str(excinfo.value)


def test_payload_without_credentials_is_rejected(vault):
    _set_state(vault, mode="ok", accounts={"acct": {"quote": "USDC"}})
    path = _write_keys(vault, {"exchange": "binance", "keychain": "acct"})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "no apiKey/private_key" in str(excinfo.value)


def test_vault_is_read_once_per_process(vault):
    _set_state(
        vault,
        mode="ok",
        accounts={"acct": {"apiKey": "k", "apiSecret": "s"}},
    )
    path = _write_keys(vault, {"exchange": "binance", "keychain": "acct"})

    procedures.load_user_info("binance_01", api_keys_path=str(path))
    procedures.load_user_info("binance_01", api_keys_path=str(path))

    calls = (vault / "资金" / "fundd" / "calls.txt").read_text(encoding="utf-8")
    assert calls.splitlines() == ["acct"]


def test_load_exchange_key_secret_passphrase_uses_vault(vault):
    _set_state(
        vault,
        mode="ok",
        accounts={"acct": {"apiKey": "k", "apiSecret": "s", "passphrase": "p"}},
    )
    path = _write_keys(vault, {"exchange": "okx", "keychain": "acct"})

    assert procedures.load_exchange_key_secret_passphrase(
        "binance_01", api_keys_path=str(path)
    ) == ("okx", "k", "s", "p")


def test_env_backed_entry_reads_variables_and_drops_markers(vault, monkeypatch, caplog):
    monkeypatch.setenv("PB_BINANCE_01_KEY", "env-key")
    monkeypatch.setenv("PB_BINANCE_01_SECRET", "env-secret")
    path = _write_keys(
        vault,
        {
            "exchange": "binance",
            "account_type": "portfolio_margin",
            "quote": "USDC",
            "envPrefix": "PB_BINANCE_01",
        },
    )

    with caplog.at_level("INFO"):
        info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "env-key"
    assert info["secret"] == "env-secret"
    assert "envPrefix" not in info
    assert "keychain" not in info
    assert "environment variables with prefix PB_BINANCE_01" in caplog.text
    assert "env-key" not in caplog.text
    assert "env-secret" not in caplog.text


def test_env_backed_entry_optional_passphrase(vault, monkeypatch):
    monkeypatch.setenv("PB_OKX_KEY", "env-key")
    monkeypatch.setenv("PB_OKX_SECRET", "env-secret")
    monkeypatch.setenv("PB_OKX_PASSPHRASE", "env-pass")
    path = _write_keys(
        vault, {"exchange": "okx", "envPrefix": "PB_OKX"}
    )

    assert procedures.load_exchange_key_secret_passphrase(
        "binance_01", api_keys_path=str(path)
    ) == ("okx", "env-key", "env-secret", "env-pass")


def test_env_backed_missing_variable_fails_closed(tmp_path, monkeypatch):
    monkeypatch.delenv("PB_BINANCE_01_KEY", raising=False)
    monkeypatch.setenv("PB_BINANCE_01_SECRET", "env-secret")
    path = _write_keys(
        tmp_path,
        {
            "exchange": "binance",
            "key": "file-key",
            "secret": "file-secret",
            "envPrefix": "PB_BINANCE_01",
        },
    )

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    message = str(excinfo.value)
    assert "missing: PB_BINANCE_01_KEY" in message
    assert "env-secret" not in message
    assert "file-secret" not in message


def test_env_backed_secret_missing_fails_closed(tmp_path, monkeypatch):
    monkeypatch.setenv("PB_BINANCE_01_KEY", "env-key")
    monkeypatch.delenv("PB_BINANCE_01_SECRET", raising=False)
    path = _write_keys(tmp_path, {"exchange": "binance", "envPrefix": "PB_BINANCE_01"})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "PB_BINANCE_01_SECRET" in str(excinfo.value)


def test_env_backed_ignores_stale_plaintext_and_warns(vault, monkeypatch, caplog):
    monkeypatch.setenv("PB_BINANCE_01_KEY", "env-key")
    monkeypatch.setenv("PB_BINANCE_01_SECRET", "env-secret")
    path = _write_keys(
        vault,
        {
            "exchange": "binance",
            "key": "file-key",
            "secret": "file-secret",
            "envPrefix": "PB_BINANCE_01",
        },
    )

    with caplog.at_level("INFO"):
        info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "env-key"
    assert info["secret"] == "env-secret"
    assert "ignoring plaintext key, secret" in caplog.text


def test_env_and_keychain_together_are_rejected(vault, monkeypatch):
    monkeypatch.setenv("PB_BINANCE_01_KEY", "env-key")
    monkeypatch.setenv("PB_BINANCE_01_SECRET", "env-secret")
    path = _write_keys(
        vault,
        {
            "exchange": "binance",
            "keychain": "acct",
            "envPrefix": "PB_BINANCE_01",
        },
    )

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "both keychain and envPrefix" in str(excinfo.value)


def test_env_prefix_must_be_non_empty(tmp_path):
    path = _write_keys(tmp_path, {"exchange": "binance", "envPrefix": "  "})

    with pytest.raises(credential_source.CredentialSourceError) as excinfo:
        procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert "envPrefix must be a non-empty string" in str(excinfo.value)


def test_env_backed_entry_does_not_touch_the_vault(vault, monkeypatch):
    monkeypatch.setenv("PB_BINANCE_01_KEY", "env-key")
    monkeypatch.setenv("PB_BINANCE_01_SECRET", "env-secret")
    _set_state(vault, mode="raise", exc="vault must not be read")
    path = _write_keys(vault, {"exchange": "binance", "envPrefix": "PB_BINANCE_01"})

    info = procedures.load_user_info("binance_01", api_keys_path=str(path))

    assert info["key"] == "env-key"
    assert info["secret"] == "env-secret"
