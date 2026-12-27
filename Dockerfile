# syntax=docker/dockerfile:1
#
# Packages the Linux binaries of a release; it does not compile sinqtt. The Docker workflow
# (.github/workflows/docker.yml) downloads them into dist/ first. To build an image locally:
#
#   gh release download v1.2.0 --pattern 'sinqtt-linux-*' --dir dist
#   docker buildx build --platform linux/arm64 --load -t sinqtt .

# Picks the binary for the target platform. It runs on the build platform, so building
# for other architectures needs no emulation.
FROM --platform=$BUILDPLATFORM busybox:1@sha256:850f8d5ddea5167d5818f023fbbf809d9dcffc9d3c844e597e26b27b401ab7d5 AS select
ARG TARGETARCH
ARG TARGETVARIANT
COPY dist/ /dist/
RUN case "$TARGETARCH$TARGETVARIANT" in \
        amd64*) arch=x86_64 ;; \
        arm64*) arch=aarch64 ;; \
        armv7) arch=armv7 ;; \
        *) echo "No sinqtt binary for $TARGETARCH$TARGETVARIANT" >&2; exit 1 ;; \
    esac \
    && cp "/dist/sinqtt-linux-$arch" /sinqtt \
    && chmod 0755 /sinqtt

# The binaries need glibc; distroless/cc has it, CA certificates, and nothing else. It is not
# pinned, so that the monthly build of the image gets its security fixes.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=select /sinqtt /usr/local/bin/sinqtt
ENTRYPOINT ["/usr/local/bin/sinqtt"]
# --daemon retries the connection when the broker is not up yet, as in a Compose start.
CMD ["--config", "/etc/sinqtt/config.yml", "--daemon"]
