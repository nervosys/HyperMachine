## Replay Comparison: `live-c128` vs `queued-1536-c192`

- **Baseline:** `live-c128` (128/128 episodes ok, concurrency 128, api `daytona-v0`, elapsed 32.22s)
- **Candidate:** `queued-1536-c192` (1536/1536 episodes ok, concurrency 192, api `daytona-v0`, elapsed 295.35s)

### Provenance Notices

- episodes_sha256 differs: baseline=c87fb604fe26 vs candidate=45312ea4b8dc
- concurrency differs: baseline=128 vs candidate=192
- environment differs: baseline=Some("wsl2-linux-process-2x140-2cp-redis") vs candidate=Some("wsl2-linux-process-2x64-2cp-redis-fifo")

| Metric | Baseline | Candidate | Delta | Delta % |
| --- | ---: | ---: | ---: | ---: |
| `create_to_ready_p50` | 16127.755 ms | 35007.297 ms | +18879.542 ms | +117.06% |
| `create_to_ready_p95` | 30808.203 ms | 40934.901 ms | +10126.698 ms | +32.87% |
| `create_to_ready_p99` | 31970.244 ms | 41272.018 ms | +9301.774 ms | +29.09% |
| `create_http_p50` | 14373.666 ms | 4385.449 ms | -9988.217 ms | -69.49% |
| `command_rtt_p50` | 4.897 ms | 7.877 ms | +2.980 ms | +60.85% |
| `command_rtt_p95` | 9.956 ms | 23.672 ms | +13.716 ms | +137.77% |
| `command_rtt_p99` | 15.978 ms | 50.427 ms | +34.449 ms | +215.60% |
| `admission_wait_p50` | 0.020 ms | 31090.125 ms | +31090.105 ms | +155450525.00% |
| `episodes_per_second` | 3.972 ep/s | 5.201 ep/s | +1.229 ep/s | +30.94% |
| `commands_per_second` | 15.890 cmd/s | 20.802 cmd/s | +4.912 cmd/s | +30.91% |
| `episode_error_rate` | 0.000 % | 0.000 % | +0.000 % | - |
| `exit_code_mismatch_rate` | 0.000 % | 0.000 % | +0.000 % | - |

**Gates:** PASS
