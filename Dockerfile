FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p cel-server

# Same Debian release as the build image, so the binary links the glibc it was built against.
FROM debian:bookworm-slim
# cel runs git for everything it reads from a repository, and git runs ssh for an ssh address.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git openssh-client ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home cel
COPY --from=build /src/target/release/cel-server /usr/local/bin/cel-server
COPY LICENSE cel-server/assets/datastar.LICENSE /usr/share/doc/cel/

# An empty registry is a valid start: the server comes up with no projects. The directory exists in
# the image so a fresh named volume mounted here inherits its ownership.
ENV XDG_CONFIG_HOME=/config
RUN mkdir -p /config/cel && touch /config/cel/projects.toml && chown -R cel:cel /config
USER cel
VOLUME /config
EXPOSE 7878
ENTRYPOINT ["cel-server"]
CMD ["--registry", "--bind", "0.0.0.0:7878"]
