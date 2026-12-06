# 节点程序构建: alpine (musl) 原生编译出静态二进制, 只导出程序文件
#
#   docker buildx build -f build.Dockerfile --output type=local,dest=out .
#
# CI 在 amd64 / arm64 原生 runner 上各跑一次, 产物再交给 Dockerfile 打运行镜像并发布 Release。
# 版本号与构建时刻编进程序 (自更新据构建时刻判断镜像是否换过), 本地构建为 dev / 0。
FROM rust:1.100.1-alpine AS build

RUN apk add --no-cache musl-dev gcc g++ make cmake perl

WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml clippy.toml ./
COPY server ./server

ARG CZL_PROXY_VERSION=dev
ARG CZL_PROXY_BUILD_TIME=0
ENV CZL_PROXY_VERSION=${CZL_PROXY_VERSION} \
    CZL_PROXY_BUILD_TIME=${CZL_PROXY_BUILD_TIME}

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p czl-proxy --bin czl-proxy && \
    cp target/release/czl-proxy /czl-proxy && \
    /czl-proxy version

FROM scratch AS export
COPY --from=build /czl-proxy /czl-proxy
