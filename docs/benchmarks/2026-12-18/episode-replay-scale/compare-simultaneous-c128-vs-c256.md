## Replay Comparison: `simultaneous-c128` vs `simultaneous-c256`

- **Baseline:** `simultaneous-c128` (128/128 episodes ok, concurrency 128, api `daytona-v0`, elapsed 18.56s)
- **Candidate:** `simultaneous-c256` (256/256 episodes ok, concurrency 256, api `daytona-v0`, elapsed 29.14s)

### Provenance Notices

- concurrency differs: baseline=128 vs candidate=256

| Metric | Baseline | Candidate | Delta | Delta % |
| --- | ---: | ---: | ---: | ---: |
| `create_to_ready_p50` | 6815.014 ms | 9696.044 ms | +2881.030 ms | +42.27% |
| `create_to_ready_p95` | 8577.409 ms | 14856.612 ms | +6279.203 ms | +73.21% |
| `create_to_ready_p99` | 8735.188 ms | 14874.173 ms | +6138.985 ms | +70.28% |
| `create_http_p50` | 6814.992 ms | 9696.037 ms | +2881.045 ms | +42.27% |
| `command_rtt_p50` | 17.200 ms | 13.819 ms | -3.381 ms | -19.66% |
| `command_rtt_p95` | 306.006 ms | 229.671 ms | -76.335 ms | -24.95% |
| `command_rtt_p99` | 462.563 ms | 329.363 ms | -133.200 ms | -28.80% |
| `admission_wait_p50` | 0.029 ms | 0.028 ms | -0.001 ms | -3.45% |
| `episodes_per_second` | 6.895 ep/s | 8.786 ep/s | +1.891 ep/s | +27.43% |
| `commands_per_second` | 27.580 cmd/s | 35.144 cmd/s | +7.564 cmd/s | +27.43% |
| `episode_error_rate` | 0.000 % | 0.000 % | +0.000 % | - |
| `exit_code_mismatch_rate` | 0.000 % | 0.000 % | +0.000 % | - |

**Gates:** PASS
