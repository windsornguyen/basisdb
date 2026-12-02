FROM python:3.12-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends curl jq openssl \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir hegeltest==0.5.3
WORKDIR /driver
COPY *.py ./
COPY --chmod=755 first_start_workload serial_driver_wait /opt/harness/test/v1/main/
# The Jepsen template's nodes need their limits too, and only Python draws them.
COPY --chmod=755 first_draw_knobs /opt/harness/test/v1/jepsen/
ENTRYPOINT ["python", "/driver/workload.py"]
