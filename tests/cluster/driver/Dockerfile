# The node image, built first, holds the SQL checker the driver runs.
ARG NODE_IMAGE
FROM ${NODE_IMAGE} AS node

FROM python:3.12-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends curl jq openssl \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir hegeltest==0.5.3
COPY --from=node /usr/local/bin/bdb-sqlcheck /usr/local/bin/
WORKDIR /driver
COPY *.py ./
COPY --chmod=755 first_start_workload serial_driver_wait /opt/harness/test/v1/main/
# The Jepsen template's nodes need their limits too, and only Python draws them.
COPY --chmod=755 first_draw_knobs /opt/harness/test/v1/jepsen/
COPY --chmod=755 stress.py /opt/harness/test/v1/stress/first_prepare_stress
COPY --chmod=755 stress.py /opt/harness/test/v1/stress/singleton_driver_cycle_contention
COPY --chmod=755 stress.py /opt/harness/test/v1/stress/singleton_driver_watch_catchup
ENTRYPOINT ["python", "/driver/workload.py"]
