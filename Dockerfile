# Build stage for compiling the release binary
FROM rust:1-slim-trixie AS build
WORKDIR /app

# Copy the manifest and the lock file
COPY Cargo.toml Cargo.lock ./

# Build the dependencies on their own, so that Docker caches them until the manifest changes
RUN mkdir src && echo "fn main() {}" > src/main.rs && cargo build --release --locked

# Build the application
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

# === Final stage ===
# Only glibc and CA certificates: the binary needs nothing else
FROM gcr.io/distroless/cc-debian13

# Copy the binary from the build stage
COPY --from=build /app/target/release/aws-cloudwatch-metrics-http-gateway /usr/local/bin/

# Keep glibc's malloc thresholds at their initial 128 KiB instead of letting them grow, so that
# large buffers go back to the system as soon as they are freed. Measured with a burst of 500k
# metrics: 95 MiB instead of 205 MiB stay allocated afterwards, at the same response times.
ENV MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=131072

# Expose the port the app runs on
EXPOSE 3000

# Start the application
CMD ["aws-cloudwatch-metrics-http-gateway"]
