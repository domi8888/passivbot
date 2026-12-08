# 开发与验证命令

除非另有说明，均在仓库根目录执行。

命令按权限层级分组。本地测试、本地 fake-live 场景以及使用已缓存数据的回测属于离线操作。下载和
公开探测会访问无需认证的网络端点。实盘命令和账户探测可能使用凭据，并需要 `AGENTS.md` 下的明确
批准。

## 环境准备

```bash
python3 -m venv venv
source venv/bin/activate
python3 -m pip install -e .              # live-only
# or: python3 -m pip install -e ".[full]"
# or: python3 -m pip install -e ".[dev]"
```

## 测试

```bash
pytest
pytest tests/test_specific.py
pytest tests/test_specific.py::test_name
```

## 实盘机器人（需要明确批准）

```bash
passivbot live -u {account_name}
passivbot live path/to/config.json --log-level {warning|info|debug|trace|0-3}
```

不要把这些当作冒烟测试命令。它们可能加载私钥、配置账户并创建或取消订单。

## 离线 fake-live 测试装置

```bash
PYTHONPATH=src python src/tools/run_fake_live.py \
  configs/examples/fake_live_hsl.json \
  scenarios/fake_live/hsl_long_red_restart.hjson \
  --user fake_hsl_restart_test
pytest tests/test_run_fake_live.py -m fake_live
```

`fake` 交易所只使用本地场景状态。不要把认证测试网、演示、沙盒或模拟交易会话描述为这个离线
fake-live 层级。

## 回测

```bash
passivbot backtest path/to/config.json
passivbot backtest --suite
```

## 优化

```bash
passivbot optimize path/to/config.json
passivbot optimize --suite
passivbot optimize path/to/config.json -t path/to/anchor_configs -ft long.forager,long.risk
```

当 `-ft/--fine-tune-params` 与 `-t/--start` 一起使用时，起始配置是微调锚点：优化器边界内未调优
的机器人参数固定为所选锚点的值，只优化微调选择器。基础配置中的运行时策略仍然优先，且超出
`optimize.bounds` 的 seed/锚点值会被钳制，并记录聚合的来源/键日志。

CPU 优化器会对每个去重后的 `--start` 配置做精确评估。GPU 后端默认
`optimize.gpu.seed_bootstrap.mode=auto`：对最多 128 个 seed 的池做精确评估，对更大的池先做代理
筛选，再做有上限的精确验证。只有当你有意承担对完整池精确评估的启动成本时，才使用 `mode=exact`。
GPU bootstrap 的精确计算是在 `optimize.iters` 之外额外进行的。

## Rust

```bash
cd passivbot-rust && maturin develop --release && cd ..
cd passivbot-rust && cargo test --no-default-features && cd ..
cd passivbot-rust && cargo check --tests && cd ..
```

## 常用工具

```bash
passivbot tool pareto optimize_results/.../pareto
passivbot tool pareto optimize_results/.../pareto -s configs/promoted_candidate.local.json
passivbot tool pareto optimize_results/.../pareto -l 'adg_strategy_eq>0.0' -f optimize_results/filtered_pareto
passivbot tool pareto-compress optimize_results/.../pareto 8 --output-dir selected_pareto_8
passivbot tool pareto-dash --data-root optimize_results
passivbot tool verify-hlcvs-data
passivbot tool ohlcvs-doctor --repair-catalog
passivbot tool streamline-json configs/examples/default_trailing_martingale_long.json
passivbot tool clean-config configs/private/input.json configs/private/clean.json
passivbot tool clean-config configs/private/input.json configs/private/live.json --mode live
passivbot tool clean-config configs/private/raw --dry-run --max-depth 2
passivbot tool compose-coin-overrides path/to/single_coins path/to/composed.json
passivbot tool migrate-config-v7 config_v7.json config_v8.json
passivbot tool compare-backtests path/to/v7/result path/to/v8/result
```

## 高价值陷阱提示

如果 Rust 改动似乎被忽略，先按 `rust_extension.md` 校验已加载的产物和源码戳记，再调试行为。
