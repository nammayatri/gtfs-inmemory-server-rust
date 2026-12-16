# Preprocessed GTFS data comes from a versioned data image (built by the Nandi pipeline), not git.
ARG DATA_IMAGE=gtfs-data:latest
FROM ${DATA_IMAGE} AS gtfsdata

# Multi-stage build for Rust application
FROM rust:1.93.0-slim-trixie as builder

# Install build dependencies
RUN apt-get update && apt-get install -y \
    curl \
    htop \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Set working directory
WORKDIR /app

# Copy Cargo files. Cargo.lock is required: without it cargo resolves the newest versions on
# every build, so an upstream publish can break or silently change the image.
COPY Cargo.toml Cargo.lock ./
COPY ./log-processor log-processor

# Create a dummy main.rs to build dependencies
RUN mkdir -p assets && mkdir -p src && echo "fn main() {}" > src/main.rs

# Build dependencies (this layer will be cached)
RUN cargo build --release --locked && rm -rf target/release/.fingerprint/gtfs-routes-service-*

# Remove dummy main.rs and copy actual source code
RUN rm src/main.rs
COPY src ./src
# Committed assets = CSVs only; the preprocessed JSON/shards come from the data image below.
COPY assets ./assets

# Build the application
RUN cargo build --release --locked

COPY dhall-configs ./dhall-configs

# Preprocessed data from the pinned image, after the build so a data change doesn't bust the Rust cache.
COPY --from=gtfsdata /data/ ./assets/

# Pre-build snapshot.bin for fast boot. This is also the check that the code can read the data:
# it fails if any feed of the data image, or its trips, cannot be served, and the image must not
# be built then.
RUN DHALL_CONFIG=./dhall-configs/dev/build_snapshot.dhall \
    ./target/release/gtfs-routes-service --build-snapshot

# Runtime stage
FROM ubuntu:24.04

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user
RUN useradd -r -s /bin/false app

# Set working directory
WORKDIR /app

# Copy binary from builder stage
COPY --from=builder /app/target/release/gtfs-routes-service /app/gtfs-routes-service
# The GTFS editor's feed tool (docs/gtfs-editor.md section 18): import a feed's
# zip into the editor tables, export one, compare or validate - run by hand from
# a pod when feeds move to the tables; the server never calls it
COPY --from=builder /app/target/release/gtfs_feed /app/gtfs_feed
COPY --from=builder /app/assets /app/assets
COPY --from=builder /app/dhall-configs /app/dhall-configs
# GTFS editor dashboard: static files served at /internal/gtfs-editor/ui/
COPY editor-ui /app/editor-ui
COPY --from=builder /app/log-processor /usr/sbin/log-processor

# Default to preprocessed mode; k8s overrides DHALL_CONFIG with a mounted config.
ENV DHALL_CONFIG=./dhall-configs/dev/build_snapshot.dhall

# Set proper permissions
RUN chmod +x /usr/sbin/log-processor

# Expose port
EXPOSE 8000

# Health check
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:8000/ready || exit 1

# Run the application
CMD ["./gtfs-routes-service"]
