;;===----------------------------------------------------------------------===
;; Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
;; SPDX-License-Identifier: MIT
;;===----------------------------------------------------------------------===

(ns basisdb.append
  "Elle's list-append workload over Txn, checked strict serializable.

  Each list is one key holding a JSON array. A transaction reads every key it
  touches in one read-only Txn, runs its reads and appends against that
  snapshot, and, if it appends, commits the new lists in a second Txn whose
  compares require every key it read to keep the mod revision it read. That
  Txn applies at one log position or not at all, so the whole transaction
  takes effect there."
  (:require [basisdb.jepsen :as bj]
            [cheshire.core :as json]
            [clj-commons.slingshot :refer [throw+ try+]]
            [jepsen [checker :as checker]
                    [client :as client]
                    [generator :as gen]]
            [jepsen.checker.timeline :as timeline]
            [jepsen.tests.cycle.append :as append])
  (:import (java.nio.charset StandardCharsets)
           (java.util Base64)))

(defn- b64
  [^String text]
  (.encodeToString (Base64/getEncoder) (.getBytes text StandardCharsets/UTF_8)))

(defn- unb64
  [^String text]
  (String. ^bytes (.decode (Base64/getDecoder) text) StandardCharsets/UTF_8))

;; Every list key starts here, which puts the workload and its sessions in one range.
(def key-prefix "append/")

(defn- list-key
  [k]
  (b64 (str key-prefix k)))

(defn- snapshot!
  "The list and mod revision of each key, read in one Txn."
  [test leader ks]
  (let [request  {:success (mapv (fn [k] {:requestRange {:key (list-key k)}}) ks)}
        response (bj/with-leader-retry! test leader key-prefix #(bj/rpc! test % "Txn" request))]
    (into {}
          (map (fn [k {:keys [responseRange]}]
                 (let [kv (first (:kvs responseRange))]
                   [k {:list     (if kv (vec (json/parse-string (unb64 (:value kv)))) [])
                       :revision (or (:modRevision kv) "0")}]))
               ks
               (:responses response)))))

(defn- apply-txn
  "The completed micro-ops and the lists the appends leave, run against snapshot."
  [snapshot txn]
  (reduce (fn [[done lists] [f k v]]
            (case f
              :r      [(conj done [f k (get lists k)]) lists]
              :append [(conj done [f k v]) (update lists k conj v)]))
          [[] (update-vals snapshot :list)]
          txn))

(defn- commit-request
  [snapshot lists appended]
  {:compare (mapv (fn [[k {:keys [revision]}]]
                    {:target "TARGET_MOD" :key (list-key k) :modRevision revision})
                  snapshot)
   :success (mapv (fn [k] {:requestPut {:key (list-key k) :value (b64 (json/generate-string (get lists k)))}})
                  appended)})

(defn- run-txn!
  "Whether the transaction committed, and its completed micro-ops."
  [test leader session sequence txn]
  (let [snapshot      (snapshot! test leader (distinct (map second txn)))
        [done lists]  (apply-txn snapshot txn)
        appended      (distinct (for [[f k] txn :when (= f :append)] k))]
    (if (empty? appended)
      [true done]
      (let [request  (assoc (commit-request snapshot lists appended)
                            :clientId session
                            :sequence (bj/next-sequence! sequence))
            response (bj/with-leader-retry! test leader key-prefix #(bj/rpc! test % "Txn" request))]
        [(boolean (:succeeded response)) done]))))

(defrecord AppendClient [leader session sequence]
  client/Client
  (open! [this _test _node]
    (assoc this :leader (atom nil) :session (atom nil) :sequence (atom 0)))

  (setup! [_ _test])

  (invoke! [_ test op]
    (if-let [session (bj/ensure-session! test leader session key-prefix)]
      (try+
        (let [[committed done] (run-txn! test leader session sequence (:value op))]
          (if committed
            (assoc op :type :ok :value done)
            (assoc op :type :fail :error :compare-failed)))
        (catch [:type ::bj/no-leader] e
          (assoc op :type :info :error e))
        (catch [:type ::bj/rpc-error] e
          (if (bj/recoverable-rpc-error? e)
            (assoc op :type :info :error e)
            (throw+ e))))
      (assoc op :type :fail :error :no-session)))

  (teardown! [_ _test])

  (close! [_ _test])

  client/Reusable
  (reusable? [_ _test]
    true))

(defn- seed-dependency
  "Try to record a write and a dependent read on one worker. Each append
  attempt uses a fresh value in case a previous outcome was indeterminate."
  []
  (let [key -1
        writes (map (fn [v] {:f :txn :value [[:append key v]]}) (range 3))
        read-op {:f :txn :value [[:r key nil]]}
        reads (repeat 3 read-op)]
    (gen/reserve 1 (gen/phases (gen/until-ok writes) (gen/until-ok reads)) [])))

(defn workload
  "The list-append test: a few keys, so transactions conflict often."
  [opts]
  (let [elle (append/test {:key-count          8
                           :max-txn-length     4
                           :max-writes-per-key 64
                           :consistency-models [:strict-serializable]})]
    {:client    (AppendClient. nil nil nil)
     :checker   (checker/compose {:elle       (bj/client-only (:checker elle))
                                  :exceptions (bj/->NoExceptionsChecker)
                                  :timeline   (timeline/html)})
     :generator (let [steady (cond->> (:generator elle)
                                (pos? (:stagger opts)) (gen/stagger (:stagger opts))
                                (:time-limit opts)     (gen/time-limit (:time-limit opts)))]
                  ;; Even a slow warm-up leaves the concurrent workload its full window.
                  (gen/clients (gen/phases (seed-dependency) steady)))}))
