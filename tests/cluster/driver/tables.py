#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Ingest documents into one table through a client session, and check the
table's count against the rows acknowledged.

Ingests run one at a time. One whose outcome is unknown stays pending and
is resent with its sequence until acknowledged, so the node applies it once
(§6.3) and a count taken with nothing pending equals the acknowledged rows
exactly. If the session expires while an ingest is pending, the count decides
whether it landed: it adds all of the pending rows or none of them."""

import json
from threading import Lock
from typing import NamedTuple
from urllib.parse import urlencode

from antithesis import assertions
from kv import MissingKey, Refused, Replica, Unavailable, call, leader, rpc

TABLE = "docs"
UNKNOWN_SESSION = "unknown client session"


class PendingIngest(NamedTuple):
    client_id: str
    sequence: int
    body: bytes
    rows: int

    def details(self) -> dict[str, object]:
        return {"client_id": self.client_id, "sequence": self.sequence, "rows": self.rows}


def table_rows(replica: Replica) -> int:
    """The rows a linearizable count reports; a table never ingested has none."""
    try:
        return int(call(f"{replica.url}/v1/tables/{TABLE}/count", "Count", None)["rows"])
    except MissingKey:
        return 0


class Tables:
    """The ingest session, the ingest whose outcome is unknown, and the rows
    acknowledged."""

    def __init__(self) -> None:
        # Held across an ingest and the count after it, so no other ingest is in flight.
        self.lock = Lock()
        self.client_id: str | None = None
        self.sequence = 0
        self.pending: PendingIngest | None = None
        # Set when the pending ingest's session expired, so only a count can settle it.
        self.expired = False
        self.acknowledged = 0

    def ingest_and_count(self, writer: int, reader: int, documents: list[dict[str, object]]) -> None:
        """Resend the pending ingest, else send `documents`, then count the
        table. Each finds the leader from the replica index it is given."""
        with self.lock:
            if not self.expired:
                self.send(leader(writer), documents)
            replica = leader(reader)
            rows = table_rows(replica)
            details = {"rows": rows, "acknowledged": self.acknowledged, "reader": replica.node_id}
            if self.pending is not None:
                self.settle_expired(self.pending, rows, details)
                return
            assertions.always(
                rows == self.acknowledged, "Ingested rows are never lost or duplicated", details
            )
            assertions.reachable("A table is queried after ingest", details)

    def send(self, replica: Replica, documents: list[dict[str, object]]) -> None:
        if self.client_id is None:
            self.client_id = rpc(replica.url, "RegisterSession", {})["clientId"]
        resent = self.pending is not None
        if self.pending is None:
            self.sequence += 1
            body = "".join(json.dumps(document) + "\n" for document in documents).encode()
            self.pending = PendingIngest(self.client_id, self.sequence, body, len(documents))
        pending = self.pending
        query = urlencode({"client_id": pending.client_id, "sequence": pending.sequence})
        try:
            reply = call(
                f"{replica.url}/v1/tables/{TABLE}/ingest?{query}",
                "Ingest",
                pending.body,
                refused=(UNKNOWN_SESSION,),
            )
        except Refused:
            self.client_id = None
            self.expired = True
            raise Unavailable("the ingest session expired") from None
        details = {"pending": pending.details(), "reply": reply}
        assertions.always(
            int(reply["rows"]) == pending.rows, "An ingest acknowledges every row it sent", details
        )
        if resent:
            assertions.reachable("An ingest of unknown outcome is resent with its sequence", details)
        self.acknowledged += pending.rows
        self.pending = None

    def settle_expired(
        self, pending: PendingIngest, rows: int, details: dict[str, object]
    ) -> None:
        """Count the pending ingest as acknowledged if the count holds its rows.
        No copy of it can land after the refusal, which applied after expiry."""
        details = {**details, "pending": pending.details()}
        landed = rows == self.acknowledged + pending.rows
        assertions.always(
            landed or rows == self.acknowledged,
            "An ingest whose session expired added all of its rows or none",
            details,
        )
        assertions.reachable("An ingest session expires with an ingest pending", details)
        if landed:
            self.acknowledged += pending.rows
        self.pending = None
        self.expired = False
