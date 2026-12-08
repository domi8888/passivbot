# AI 文档路由

先阅读 `../../AGENTS.md` 和 `principles.md`。然后只加载当前任务所需的文档。

## 规范契约

| 任务 | 阅读 |
|---|---|
| 交易关键故障、回退、就绪状态或数据可用性 | `error_contract.md` |
| 组件归属、实盘/回测/优化器流程 | `architecture.md` |
| 验证方式选择或代码审查 | `validation.md` |
| 日志级别、脱敏、输出端、控制台行为 | `logging_policy.md` |
| 现行架构决策依据 | `decisions.md` |

## 按任务分流

| 任务 | 阅读 |
|---|---|
| 交易所/API 集成、分页、经纪人归因 | `features/exchange_integrations.md` |
| CCXT 依赖升级 | `runbooks/ccxt_upgrade.md` |
| Rust/PyO3 构建、扩展加载、Rust 测试 | `runbooks/rust_extension.md` |
| 策略 schema、订单逻辑、风险、unstuck | `architecture.md`、`error_contract.md`、`features/strategy_runtime.md` |
| 权益硬止损（HSL）阶段、重放、清仓、冷却 | `error_contract.md`、`features/equity_hard_stop_loss.md`、`features/fill_events_manager.md` |
| K 线、OHLCV 覆盖、缺口、投影 | `error_contract.md`、`features/candlestick_manager.md`；涉及远程拉取行为时再加 `features/exchange_integrations.md` |
| 成交/PnL 摄入、手续费、覆盖率 | `error_contract.md`、`features/fill_events_manager.md`、相关交易所契约 |
| 历史运行/成交归因 | `features/runtime_attribution.md`、`features/fill_events_manager.md`、`features/live_events.md` |
| 命令、测试、回测、优化器、执行安全 | `runbooks/commands.md` |
| 版本选择、发布触发、发布准备或发布 | `runbooks/release.md` |
| 自主 PR 审查 | `runbooks/pr_review.md` |
| 崩溃发现与压力测试套件生成 | `runbooks/crash_discovery.md` |
| 结构化实盘事件 | `features/live_events.md`、`generated/live_event_registry.md` |
| 监控持久化、恢复、轮转、保留 | `features/monitor_persistence.md` |
| 特定功能的改动 | `features/README.md` 及对应的功能契约 |
| 历史事故的决策依据 | `case_studies/` 下的相关文件 |

涉及日志改造的实现工作还应阅读 `../plans/live_logging_overhaul_current_status.md` 和
`../plans/live_logging_overhaul_pr_loop_workflow.md`。这些文件属于临时项目状态，不是规范工程策略。

## 文档分类

- 规范契约陈述当前的规范性行为。
- 功能契约补充子系统特有的不变量、失败语义、验证方式和代码地图。
- 操作手册描述流程，可能包含命令。
- 生成型参考镜像代码维护的注册表。
- 案例研究和计划用于解释历史；它们不覆盖当前契约。

规范文档要保持长期有效、紧凑，不写进度台账。每条长期规则只放一个规范位置，其他地方链接过去。

运行文档检查：

```bash
PYTHONPATH=src python src/tools/check_ai_docs.py
PYTHONPATH=src python src/tools/generate_live_event_registry.py --check
pytest tests/test_ai_docs.py tests/test_live_event_registry_docs.py
```

强制上下文字数上限为 1,500 词，仅作警告。被路由文件缺失和生成型注册表过期仍会导致测试失败。

## 临时兼容路径

`principles.yaml`、`commands.md`、`pr_auto_review_loop.md` 和 `code_review_prompt.md` 保留为
现有外部自动化的窄路由。它们的规范内容分别位于 `principles.md`、`runbooks/commands.md`、
`runbooks/pr_review.md` 和 `validation.md`。只有在所有定时消费方都已迁移、且一次 changed-head
唤醒证明新的读取成功之后，才能删除这些路由。审查调度器还必须在默认分支切换后迁移基础分支过滤
条件并压缩状态；证明用的唤醒必须能发现针对新目标的 PR，而不只是加载新路径。
