# The distribution images the packaging scripts run in, each named by tag and digest. Nothing builds
# this file: packaging/images/image-of.sh reads the image of a name from it, and Dependabot proposes
# new digests for it.
FROM docker.io/library/debian:trixie@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c AS debian
FROM registry.fedoraproject.org/fedora:44@sha256:c1e457a3c398b0d7b12d060ad86ad52bab714a17faecc907deb1262fb2b72d98 AS fedora
FROM docker.io/library/archlinux:base@sha256:41533ff3bb032b592d715e3b9cb77853bb2135778af096eb618cec6e80eac08c AS archlinux
