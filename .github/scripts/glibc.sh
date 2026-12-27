# shellcheck shell=bash
# The oldest glibc that the Linux binaries support, and a distribution that has it. The
# README names it too. Debian 10, RHEL 8 and Raspberry Pi OS Buster have glibc 2.28.
# shellcheck disable=SC2034 # used by the scripts that source this file
MIN_GLIBC=2.28 MIN_GLIBC_IMAGE=debian:buster-slim
