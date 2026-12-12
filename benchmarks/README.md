# Benchmarks

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

The Python benchmark commands and their measured results belong to the archived
implementation. Use the [pinned archive](../scripts/archive/README.md) to
reproduce those runs with their original fixtures.

The maintained offline evaluation reports record RAG retrieval quality, tool
policy, injection defense and Agent outcomes.

```bash
python evals/runners/run_offline_eval_suite.py --include-agent --strict
python evals/runners/run_security_corpus.py --strict
```

Use the native workflow reports for coverage, provider recovery and release
verification. Those reports bind their results to the tested revision.
[Evaluations](../evals/README.md) · [Native cloud verification](../docs/NATIVE_CLOUD_VERIFICATION.md)
