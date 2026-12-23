BitchPixel - unsigned desktop creative studio

Rust Paint Lab remains the repository and internal engineering name.

Extract painting-alpha.tar.gz, then run ./canvas-demo in a terminal.
See README.md for supported features, controls, saving and recovery limitations.
No Rust installation or administrator privileges are required to launch.
BUILD.txt identifies the commit, Rust toolchain and native CPU target.
THIRD-PARTY-NOTICES.txt includes this target's dependency notices.
SYSTEM-LIBRARIES.txt records build-time system library imports.

Linux: requires a desktop X11/Wayland session, graphics drivers and compatible
system libraries/glibc. Built on GitHub's current Ubuntu image; this is not an
AppImage or a distribution-independent static binary. Older distributions may
not satisfy the imported GLIBC version. Native file dialogs use the XDG desktop
portal; a portal service such as xdg-desktop-portal must be available. Mesa software
Vulkan is used by CI.

macOS: native architecture follows BUILD.txt (current macos-latest generally
ARM64); no Intel universal binary, .app bundle, signing or notarization is claimed.
Gatekeeper/organization policy may prevent launching an unsigned download. Metal
requires compatible macOS and hardware. CI compilation/pixel tests are not a
physical drawing UX certification. Do not disable organizational security policy.

Windows remains a separate portable executable ZIP, with static CRT. The original
native Windows stylus diagnostic remains its own artifact. No official release.

Integration build provenance

This portable package belongs to the combined development candidate in PR #22,
based on main at 1559122943e8b6e9123b653a555f72e7a894d3e6. It includes these
reviewed dependency heads:

- PR #9: 29880bdc0f5e0ec02f89a2a56edbf27fff481abc
- PR #13: 862ac953eb4944826cda610107e23d617b3f585d
- PR #14: 41a5a4a03617ce2665b380b56e6225729e8c38c9
- PR #19: 4dedaf2f7b12be3330a27eaaf3fc2c449375d724
- PR #20: 0346829c6da0f27a73ce5f2fc1a459d9ca9b8f53
- PR #21: 7567959f03d8551837df9f4f173971281c65daa2

BUILD.txt records the GitHub Actions build commit, target, and toolchain. For
this alpha's push-built download, the commit is the source branch HEAD. GitHub
pull_request workflows instead build against a synthetic merge commit; use the
PR page's head SHA to identify the source branch commit in those runs.
