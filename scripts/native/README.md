# Native lifecycle regression probes

Run from the project's `.codex` directory in a macOS graphical login session:

```sh
python3 ../scripts/test_capture_termination.py --run
```

Without `--run`, the wrapper skips execution. AppKit requires access to the graphical session even though this test opens no window. A sandbox that prevents AppKit launch cannot run this test.

The probe imports the actual capture controller, sets its phase to Starting, and asks a windowless `NSApplication` to quit. It verifies that deferred cancellation and the controller's cleanup deadline execute while AppKit waits after `NSTerminateLater`. The deadline reports cleanup unconfirmed, then the application exits.

This proves termination can finish after a pending-start timeout. It does not prove real stream cleanup or capture authorization. No stream starts, permission request occurs, screen frame is read, or input event is posted. The executable has a watchdog, and the wrapper bounds compilation and runtime. Temporary compiler output belongs to the test and is removed afterward.
