;;===----------------------------------------------------------------------===//
;; Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
;; SPDX-License-Identifier: MIT
;;===----------------------------------------------------------------------===//

(ns basisdb.append-test
  (:require [basisdb.append :as append]
            [clojure.test :refer [deftest is]]
            [jepsen.generator.test :as simulator])
  (:import (java.util.concurrent TimeUnit)))

(defn- seed-op?
  [op]
  (= -1 (second (first (:value op)))))

(deftest slow-seed-leaves-time-for-the-read-and-the-workload
  (let [generator (:generator (append/workload {:stagger 0.1 :time-limit 60}))
        history   (simulator/simulate
                   generator
                   (fn [_ op]
                     (let [delay (if (= [[:append -1 0]] (:value op))
                                   (.toNanos TimeUnit/SECONDS 90)
                                   (.toNanos TimeUnit/MILLISECONDS 10))]
                       (assoc op :type :ok :time (+ (:time op) delay)))))
        invokes   (filter #(= :invoke (:type %)) history)
        steady    (remove seed-op? invokes)]
    (is (= [[[:append -1 0]] [[:r -1 nil]]] (map :value (filter seed-op? invokes))))
    (is (some? (first steady)))
    (is (>= (- (:time (last steady)) (:time (first steady))) (.toNanos TimeUnit/SECONDS 59)))))

(deftest failed-warmup-attempts-are-bounded
  (let [generator (:generator (append/workload {:stagger 0.1 :time-limit 1}))
        history   (simulator/simulate
                   generator
                   (fn [_ op]
                     (assoc op
                            :type (if (seed-op? op) :fail :ok)
                            :time (+ (:time op) (.toNanos TimeUnit/MILLISECONDS 10)))))
        invokes   (filter #(= :invoke (:type %)) history)]
    (is (= [[[:append -1 0]] [[:append -1 1]] [[:append -1 2]]
            [[:r -1 nil]] [[:r -1 nil]] [[:r -1 nil]]]
           (map :value (filter seed-op? invokes))))
    (is (some (complement seed-op?) invokes))))
