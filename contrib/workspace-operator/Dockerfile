FROM node:24-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends gosu && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY operator.mjs container-start.sh ./
ENV OPERATOR_STATE_DIR=/data/operator OPERATOR_CONTAINER_BIND=1
EXPOSE 8752
ENTRYPOINT ["/bin/sh", "/app/container-start.sh"]
