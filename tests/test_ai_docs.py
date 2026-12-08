from pathlib import Path

from tools.check_ai_docs import check_ai_docs


AI_DOCS_DIR = Path(__file__).resolve().parents[1] / "docs" / "ai"


def _collapse(text: str) -> str:
    """Compare contract text without depending on whitespace or line wrapping."""
    return "".join(text.split())


def _read_collapsed(path: Path) -> str:
    return _collapse(path.read_text(encoding="utf-8"))


def test_ai_documentation_has_no_structural_errors():
    errors = [issue for issue in check_ai_docs() if issue.level == "error"]
    assert errors == []


def test_compatibility_routes_point_to_canonical_documents():
    expected_routes = {
        "commands.md": "`runbooks/commands.md`",
        "pr_auto_review_loop.md": "`runbooks/pr_review.md`",
        "code_review_prompt.md": "`validation.md`",
        "principles.yaml": "canonical_document: docs/ai/principles.md",
    }

    for route_name, canonical_reference in expected_routes.items():
        compatibility_route = AI_DOCS_DIR / route_name
        assert compatibility_route.is_file()
        assert canonical_reference in compatibility_route.read_text(encoding="utf-8")


def test_pr_review_contract_preserves_scheduler_and_verdict_semantics():
    contract = _read_collapsed(AI_DOCS_DIR / "runbooks" / "pr_review.md")

    required_contracts = [
        "CI 与审查/评论元数据的摘要",
        "精确的 base、head 和有效 merge-base 标识",
        "按审查者及这些标识划定已完成审查记录的归属范围",
        "相对于目标的 production、测试、配置和契约 diff 未发生变化",
        "记录新旧 head、目标 SHA、已检查的 delta、验证情况",
        "发布前立即重新获取精确的 base 和 head，并重新计算有效 merge-base",
        "每次完成的审查都要记录审查者身份、精确的 base、head 和有效 merge-base SHA",
        "该标记只表示该审查者完成了审查，不代表批准",
        (
            "应请求进行的草稿审查仍属建议性质，并使用 `COMMENT`，除非用户明确要求对该草稿"
            "正式批准"
        ),
        "区分合法的空决策、格式错误的生产者输出与不可用输入",
        "拒绝在 Rust 之外保留、合成或重新解释策略意图的方案",
    ]

    for required_contract in required_contracts:
        assert _collapse(required_contract) in contract


def test_trading_contract_boundaries_remain_explicit():
    principles = _read_collapsed(AI_DOCS_DIR / "principles.md")
    architecture = _read_collapsed(AI_DOCS_DIR / "architecture.md")
    error_contract = _read_collapsed(AI_DOCS_DIR / "error_contract.md")

    assert _collapse("Rust 的理想订单结果就是原子的当前意图") in principles
    assert _collapse("而不是相同的原始数据可用性") in principles
    assert (
        _collapse("An absent ideal authorizes cancellation only within such a batch")
        in architecture
    )
    assert _collapse("格式错误的 Rust 理想订单批次在进入对账前即为致命错误") in error_contract


def test_release_hygiene_trigger_is_always_routed():
    principles = _read_collapsed(AI_DOCS_DIR / "principles.md")
    router = _read_collapsed(AI_DOCS_DIR / "README.md")
    release_runbook = AI_DOCS_DIR / "runbooks" / "release.md"

    assert _collapse("累计 50 条顶层用户可见条目") in principles
    assert _collapse("距离最近稳定标签已满 14 天且至少有 10 条此类条目") in principles
    assert _collapse("先请求明确许可") in principles
    assert _collapse("版本选择、发布触发、发布准备或发布") in router
    assert release_runbook.is_file()
