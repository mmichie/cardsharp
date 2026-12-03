"""Optional Rust-accelerated simulation core.

This package is the Python side of the `cardsharp_core` extension
(crates/cardsharp-core): `cardsharp.fastsim.encoding` compiles strategy
charts and rules for the core, and `cardsharp.fastsim.runner` exposes the
run surface with transparent fallback to the pure-Python reference engine
when the extension is missing or a feature is unsupported.

The extension is built with `uv sync --extra fast` and requires a Rust
toolchain. Everything in cardsharp works without it.
"""

from cardsharp.fastsim.encoding import (
    CORE_AVAILABLE,
    encode_composition_table,
    encode_counting_config,
    encode_strategy_table,
    make_core_rules,
    rules_kwargs,
)
from cardsharp.fastsim.runner import (
    EngineChoice,
    SimulationRun,
    attach_cv_from_cells,
    resolve_engine,
    run_fast_batch,
    run_fast_cv,
    run_fast_paired,
    run_fast_per_deal,
    run_fast_rule_comparison,
    simulate,
    strategy_is_encodable,
)
from cardsharp.fastsim.session import open_session

__all__ = [
    "CORE_AVAILABLE",
    "EngineChoice",
    "SimulationRun",
    "attach_cv_from_cells",
    "encode_composition_table",
    "encode_counting_config",
    "encode_strategy_table",
    "make_core_rules",
    "open_session",
    "resolve_engine",
    "rules_kwargs",
    "run_fast_batch",
    "run_fast_cv",
    "run_fast_paired",
    "run_fast_per_deal",
    "run_fast_rule_comparison",
    "simulate",
    "strategy_is_encodable",
]
