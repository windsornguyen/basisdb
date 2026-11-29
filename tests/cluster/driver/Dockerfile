FROM python:3.12-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends curl jq \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir antithesis==0.4.1 hegeltest==0.5.3
WORKDIR /driver
COPY *.py ./
RUN mkdir -p /opt/antithesis && ln -s /driver /opt/antithesis/catalog
COPY --chmod=755 first_start_workload serial_driver_wait /opt/antithesis/test/v1/main/
# The Jepsen template's nodes need their limits too, and only Python draws them.
COPY --chmod=755 first_draw_knobs /opt/antithesis/test/v1/jepsen/
ENTRYPOINT ["python", "/driver/workload.py"]
