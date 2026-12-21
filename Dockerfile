# Build: docker build -t json-server-rs .
# Run:   docker run --rm -p 3000:3000 -v "$PWD:/data" json-server-rs            (serves ./db.json)
#        docker run --rm -p 3000:3000 -v "$PWD:/data" json-server-rs other.json

FROM rust:1-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

# distroless "cc" has the glibc the binary links against, and nothing else
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/json-server-rs /usr/local/bin/json-server-rs
WORKDIR /data
# listen on all interfaces so the published port works; inside a container that is still private to Docker
ENV HOST=0.0.0.0 PORT=3000
EXPOSE 3000
ENTRYPOINT ["json-server-rs"]
CMD ["db.json"]
