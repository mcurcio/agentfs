# The test-only disk driver of ci/e2e-csi-disk.sh (driver.py). Built with
#   docker build -t disk-driver:ci --build-context proto=crates/agentfs-csi/proto \
#     --build-context ci=ci ci/disk-driver
FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      python3-grpcio python3-grpc-tools python3-protobuf libprotobuf-dev \
      dmsetup e2fsprogs xfsprogs mount util-linux \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /driver
COPY --from=proto csi.proto .
RUN python3 -m grpc_tools.protoc -I. -I/usr/include --python_out=. --grpc_python_out=. csi.proto
COPY --from=ci lib.sh .
COPY driver.py .
ENTRYPOINT ["python3", "/driver/driver.py"]
