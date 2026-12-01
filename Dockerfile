# Build stage for compiling the release binary. It always runs on the architecture of the
# build machine and cross-compiles for the target one: emulating the target is far slower.
FROM --platform=$BUILDPLATFORM rust:1-slim-trixie AS build
WORKDIR /app

# Install the C toolchain and the Rust standard library of both supported architectures
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        gcc-x86-64-linux-gnu libc6-dev-amd64-cross \
        gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc

# Name the Rust target of the image being built: Docker's amd64 is x86_64, arm64 is aarch64
ARG TARGETARCH
RUN echo "$TARGETARCH" \
    | sed 's/amd64/x86_64/; s/arm64/aarch64/; s/$/-unknown-linux-gnu/' > /rust-target

# Copy the manifest and the lock file
COPY Cargo.toml Cargo.lock ./

# Build the dependencies on their own, so that Docker caches them until the manifest changes
RUN mkdir src && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked --target "$(cat /rust-target)"

# Build the application
COPY src ./src
RUN touch src/main.rs \
    && cargo build --release --locked --target "$(cat /rust-target)" \
    && cp "target/$(cat /rust-target)/release/aws-cloudwatch-metrics-http-gateway" /usr/local/bin/

# === Final stage ===
# Only glibc and CA certificates: the binary needs nothing else
FROM gcr.io/distroless/cc-debian13

# Copy the binary from the build stage
COPY --from=build /usr/local/bin/aws-cloudwatch-metrics-http-gateway /usr/local/bin/

# Keep glibc's malloc thresholds at their initial 128 KiB instead of letting them grow, so that
# large buffers go back to the system as soon as they are freed. Measured with a burst of 500k
# metrics: 95 MiB instead of 205 MiB stay allocated afterwards, at the same response times.
ENV MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072

# Expose the port the app runs on
EXPOSE 3000

# Start the application
CMD ["aws-cloudwatch-metrics-http-gateway"]
