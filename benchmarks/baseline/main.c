//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

#include "w3.h"

#include <string.h>

static const struct {
  const char *name;
  int (*run)(int argc, char **argv);
} MODES[] = {
    {"sync", sync_main}, {"mem", mem_main},       {"wal", wal_main},
    {"net", net_main},   {"verify", verify_main},
};

int main(int argc, char **argv) {
  for (size_t i = 0; argc > 1 && i < sizeof MODES / sizeof MODES[0]; i++) {
    if (strcmp(argv[1], MODES[i].name) == 0) {
      return MODES[i].run(argc, argv);
    }
  }
  die("usage: w3 sync|mem|wal|net|verify ARGS...");
}
