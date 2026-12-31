FROM docker.io/library/rust:1-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release

FROM docker.io/library/debian:trixie-slim
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates tini tzdata && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --uid 1000 --create-home wayfare && \
    install -d -o wayfare -g wayfare /var/lib/wayfare /var/cache/wayfare
COPY --from=build /src/target/release/wayfare /usr/local/bin/wayfare
ENV XDG_CONFIG_HOME=/etc XDG_DATA_HOME=/var/lib XDG_CACHE_HOME=/var/cache
USER wayfare
VOLUME /var/lib/wayfare /var/cache/wayfare
# Only SIGINT triggers a clean shutdown.
STOPSIGNAL SIGINT
ENTRYPOINT ["tini", "--", "wayfare"]
EXPOSE 3000
CMD ["web", "--listen", "0.0.0.0:3000"]
