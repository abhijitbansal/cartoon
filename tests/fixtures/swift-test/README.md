`compile-failure.log` is a hand-authored log (not captured from a real run), modelled on `swift build` failure output, for the build-diagnostics fallback test in `src/adapters/swift_test.rs`. The `.xml` files are xunit output.

`compile-failure-color.log` is the same kind of log with the ANSI colour sequences Swift 6.4.2 writes even to a pipe (`path:line:col: ESC[1;31merror: ESC[1;39m...`, measured in the final review: 13 sequences in `swift build 2>&1`, none with `NO_COLOR=1`). Hand-constructed with real ESC bytes, not captured.

The sets `issues`, `arguments` and `*crash*` (`<name>.stdout`, `.stderr`, `.xml`, `-swift-testing.xml`) are recorded from Swift 6.4.4 `swift test` on throwaway packages, with paths rewritten to `/Users/dev/Demo`. A truncated `-swift-testing.xml` is what a crashed Swift Testing process leaves. `no-parallel-crash` has no XCTest `.xml` because SwiftPM writes none under `--no-parallel`.
