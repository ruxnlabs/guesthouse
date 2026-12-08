# Where the app, the screen, the daemon and their helpers are built: Ubuntu 24.04, the oldest system a
# release runs on, so what they ask of glibc is at most its 2.39. GTK 4.14 and libadwaita 1.5 are the
# screen's floor (it builds without HDR here, and install.sh keeps the build that fits). The app's GPUI
# links xkbcommon and XCB and opens Wayland's client, Vulkan and fontconfig itself. Rust is Ubuntu's own
# newest, at the workspace's rust-version or later.
FROM docker.io/library/ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev git ca-certificates xz-utils binutils \
      pkg-config rustc-1.97 cargo-1.97 libgtk-4-dev libadwaita-1-dev libxkbcommon-dev \
      libxkbcommon-x11-dev libxcb1-dev libfreetype-dev libfontconfig-dev \
    && rm -rf /var/lib/apt/lists/*
ENV PATH=/usr/lib/rust-1.97/bin:$PATH
