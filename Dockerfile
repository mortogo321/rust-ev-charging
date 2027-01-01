# syntax=docker/dockerfile:1

# Not older than the `rust-version` of Cargo.toml.
FROM rust:1.101-slim-trixie AS build
WORKDIR /src
COPY . .
# The query macros check against .sqlx, so the build needs no database.
ENV SQLX_OFFLINE=true
# The binary is copied out because a cache mount is not part of the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked -p csms && cp target/release/csms /usr/local/bin/csms

# Of the same Debian release as the build stage, so that glibc matches.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /usr/local/bin/csms /usr/local/bin/csms
# The defaults of the program are loopback, which nothing outside the container can reach.
ENV API_ADDRESS=0.0.0.0:8080 \
    ADMIN_ADDRESS=0.0.0.0:9090
# Operators, stations, metrics and health checks.
EXPOSE 8080 9000 9090
ENTRYPOINT ["csms"]
CMD ["serve"]
