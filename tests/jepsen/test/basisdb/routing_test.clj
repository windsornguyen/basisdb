;;===----------------------------------------------------------------------===
;; Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
;; SPDX-License-Identifier: MIT
;;===----------------------------------------------------------------------===

(ns basisdb.routing-test
  (:require [basisdb.jepsen :as bj]
            [clojure.test :refer [deftest is]]
            [slingshot.slingshot :refer [throw+]]))

(def cluster {:nodes ["left" "right"]})

(defn split-status
  [_ node]
  (let [left? (= "left" node)]
    {:mode (if left? "leader" "follower")
     :ranges [{:endKey "YXBwZW5kLw==" ; append/
               :mode (if left? "leader" "follower")}
              {:startKey "YXBwZW5kLw=="
               :mode (if left? "follower" "leader")}]}))

(deftest discovers-the-workload-range-leader
  (with-redefs [bj/status! split-status]
    (is (= "left" (bj/current-leader cluster "a")))
    (is (= "right" (bj/current-leader cluster "append/")))
    (is (= "right" (bj/current-leader cluster bj/kv-prefix)))))

(deftest rediscovers-the-same-range-after-a-stale-leader-refusal
  (with-redefs [bj/status! split-status]
    (let [cached (atom "left")
          calls  (atom [])
          invoke (fn [node]
                   (swap! calls conj node)
                   (when (= node "left")
                     (throw+ {:type :basisdb.jepsen/rpc-error
                              :status 400
                              :body {:code "failed_precondition"
                                     :details [{:type "basisdb.kv.v1.NotLeader"}]}}))
                   :success)]
      (is (= :success (bj/with-leader-retry! cluster cached "append/" invoke)))
      (is (= ["left" "right"] @calls))
      (is (= "right" @cached)))))
