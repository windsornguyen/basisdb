FROM clojure:temurin-21-lein-2.13.1-bookworm AS build
WORKDIR /src
COPY project.clj .
RUN lein deps
COPY src src
RUN lein uberjar

FROM eclipse-temurin:21.0.13_9-jdk-noble
RUN apt-get update && apt-get install -y --no-install-recommends curl git jq \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/basisdb-jepsen.jar /opt/jepsen/basisdb-jepsen.jar
COPY --chmod=755 commands/singleton_driver_jepsen commands/singleton_driver_jepsen_append \
    /opt/harness/test/v1/jepsen/
WORKDIR /var/lib/jepsen
ENTRYPOINT ["sleep", "infinity"]
