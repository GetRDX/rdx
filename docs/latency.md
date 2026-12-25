# Measure input latency

The macOS development viewer can measure how long it takes to see the effect of a key press, click, or pointer move. A responder on the host changes a patch on screen. The viewer records the first changed frame and the time it took to display it.

## Prepare a test session

Use two test Macs you control. The benchmark starts the responder over SSH, launches a development viewer with its latency probe enabled, and sends synthetic input. Keep both displays awake and unlocked. Close other development viewers and keep the test window visible.

Check the available controls before running the benchmark.

```sh
python3 scripts/latency_bench.py --help
python3 scripts/latency_compare.py --help
```

Set `--target` to the host you can already join. Supply an SSH alias for the same host with `--ssh-host` and the development viewer executable with `--viewer-bin`. Choose an output directory outside the checkout. Treat raw reports as private.

## Compare two reports

Keep the input mode, picture pattern, viewer size, and network path the same. Change one setting between runs. Check invalid and missing trials before comparing percentiles.

```sh
python3 scripts/latency_compare.py "$BASELINE_REPORT" "$CANDIDATE_REPORT"
```

The median describes a typical response. The 90th and 99th percentiles help identify stalls. Use the capture, network, decode, and presentation timings to locate delays. The comparison tool rejects incompatible settings by default.

For browser sessions, see [guest latency](guest-latency.md). For measurements with a Windows endpoint, see [latency on Windows](latency-windows.md).
