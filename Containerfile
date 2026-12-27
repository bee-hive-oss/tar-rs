FROM docker.io/library/rust:1.100.0-slim-trixie

# Build dependencies for the checksummed GNU tar 1.35 reference,
# plus tools the official suite and starter harness need.
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 ca-certificates curl make xz-utils gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add clippy

ARG GNU_VERSION=1.35
ARG GNU_SHA256=4d62ff37342ec7aed748535323930c7cf94acf71c3591882b26a7ea50f3edc16
ARG GNU_TARBALL=tar-1.35.tar.xz
RUN curl -fsSL -o /tmp/gnu.tarball "https://ftpmirror.gnu.org/gnu/tar/tar-1.35.tar.xz" \
    && echo "${GNU_SHA256}  /tmp/gnu.tarball" | sha256sum -c \
    && mkdir /tmp/gb && tar -xJf /tmp/gnu.tarball -C /tmp/gb \
    && cd /tmp/gb/tar-1.35 && FORCE_UNSAFE_CONFIGURE=1 ./configure --prefix=/usr/local >/dev/null && make -j"$(nproc)" >/dev/null && make install >/dev/null \
    && /usr/local/bin/tar --version | head -n 1 \
    && cd / && rm -rf /tmp/gb /tmp/gnu.tarball

WORKDIR /work
