## Unreleased

* Added `callHook` RPC handler and `TapwingBinding.registerHook` / `unregisterHook` / `clearHooks` with live active-route `BuildContext` lookup for opt-in gray-box inner-loop hooks.
* The `hello` event now carries `version` (`driverVersion`, kept in lockstep with `pubspec.yaml` and the CLI) alongside `protocol`, so the host CLI can warn on CLI/driver version skew and fail fast on an incompatible wire protocol.
* The `hello` event carries `driver: tapwing_driver_hello_v1`. `tapwing test` looks for that literal (and the driver's older strings) in the installed app to skip the 15 s handshake wait for a build without the driver; it exists only in builds where the driver starts.
* `scrollUntilVisible` no longer waits out the whole coast of a long fling between swipes: the next swipe starts once the content, observed through the semantics tree, moves slower than 300 logical px/s. On the iOS Simulator (`BouncingScrollPhysics`) the wait between swipes used to run into the 1.5 s settle cap every time. The target is still checked before every swipe, the step still ends with a full settle, and the target is checked again at rest. The number of swipes can differ.
* Settle no longer waits without limit for a single HTTP request or pending image: each counts as busy for at most 5 s (`configure` `settleLoadTimeoutMs`, `0` = no bound), and requests whose URL matches `configure` `settleHttpIgnore` never count. Both stay in the HTTP request log.
* `tapOn` and `tapPoint` with `retryIfNoChange` do not repeat a tap when a platform channel call that started after it still awaits its reply. The handler ran and waits for the platform, typically behind a system alert that on iOS can leave the lifecycle at `resumed`, so the semantics tree alone looked unchanged and the retry tapped the widget under the alert. Calls that were pending before the tap, calls that already got a reply and `flutter/*` channels do not count.
* A reply that reports a settle `timeout` carries `settleBusy`, the list of what was still busy when the settle gave up. An entry is a `channel` (with the channel name, `pendingMs` and `calls`), `http`, `images`, `keyboard`, `animation` or `frames`. The driver never decodes a channel message, so no method name or argument is reported. The field is additive and an older host ignores it.

## 0.1.1

* The driver stays off in release builds unless the app is built with `--dart-define=TAPWING_ALLOW_RELEASE=true`. Profile and debug builds are unchanged.
* HTTP request log: URLs inside header values (`Location`, `Referer`, `Content-Location`, `Link`, `Refresh`) are redacted like the request URL.
* The connection to the host rejects request lines longer than 4 MiB, and an app left running with no host for a minute dials once a second instead of every 150 ms.

## 0.1.0

* Initial release of the in-app Flutter driver, version-locked with the `tapwing` CLI (`v0.1.0`).
* Semantics tree snapshot, Maestro 2.12.1 selector engine, reactive waits, engine-boundary input injection, F7 app health diagnostics, and Android + iOS Simulator support.
