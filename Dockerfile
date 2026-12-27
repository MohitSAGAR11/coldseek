# The embedding model, in its own stage so that code changes never fetch it again.
FROM alpine:3.23 AS model
RUN apk add --no-cache curl
COPY scripts/fetch-model.sh /fetch-model.sh
RUN sh /fetch-model.sh /model && rm /model/.gitignore

# The workspace with every source file emptied. BuildKit compares this stage by
# content, so the dependency build below is reused until a manifest changes.
FROM alpine:3.23 AS manifests
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN find crates -type f ! -name Cargo.toml \
        ! -path '*/src/lib.rs' ! -path '*/src/main.rs' ! -path '*/src/bin/*' \
        ! -path '*/benches/*' ! -path '*/examples/*' -delete \
    && find crates -type d -empty -delete \
    && find crates -name '*.rs' -exec sh -c 'for f; do echo "fn main() { }" >"$f"; done' _ {} +

FROM rust:1.100.1-slim-trixie AS build
# The tokenizer library has C++ parts.
RUN apt-get update && apt-get install -y --no-install-recommends g++ && rm -rf /var/lib/apt/lists/*
ARG CARGO_BUILD_JOBS=4
ENV CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS
WORKDIR /src
# rust-toolchain.toml names the exact compiler, which may be newer than the image.
COPY --from=manifests /src/rust-toolchain.toml ./
RUN rustup set profile minimal && rustup toolchain install
COPY --from=manifests /src ./
RUN cargo build --release --locked -p coldseek-server
COPY crates crates
# Cargo goes by file times, and these can be older than the empty files above.
RUN find crates -name '*.rs' -exec touch {} + && cargo build --release --locked -p coldseek-server

# glibc, libstdc++ and CA certificates. No shell, no package manager, not root.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=model /model /model
COPY --from=build /src/target/release/coldseek-server /coldseek-server
ENV COLDSEEK_MODEL_DIR=/model
# glibc gives threads heaps of their own, up to 8 per CPU, and memory freed in one
# is of no use to the others. With its default, 8 heavy searches at once took a
# server on 100,000 papers to 454 MB in 3 minutes and still rising. With two heaps
# it stayed at 259 MB.
ENV MALLOC_ARENA_MAX=2
EXPOSE 8080
ENTRYPOINT ["/coldseek-server"]
