# The image every trial agent runs in. It holds no credentials and no ting
# configuration; everything a trial needs is mounted per trial.
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends bash ca-certificates curl git jq python3 socat procps \
 && rm -rf /var/lib/apt/lists/*
