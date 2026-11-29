;;===----------------------------------------------------------------------===
;; Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
;; SPDX-License-Identifier: MIT
;;===----------------------------------------------------------------------===

(defproject basisdb-jepsen "0.0.1-SNAPSHOT"
  :description "Jepsen tests for BasisDB Raft"
  :license {:name "MIT"
            :url "https://opensource.org/licenses/MIT"}
  :main basisdb.jepsen
  :uberjar-name "basisdb-jepsen.jar"
  :jvm-opts ["-Djava.awt.headless=true"]
  :profiles {:uberjar {:aot :all}}
  :dependencies [[org.clojure/clojure "1.12.4"]
                 [jepsen "0.3.11"]
                 [cheshire "6.1.0"]
                 [http-kit "2.8.1"]
                 [org.clj-commons/slingshot "0.13.0"]])
