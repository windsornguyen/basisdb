# A static binary, so one build runs unchanged on every host under test.
CFLAGS = -O2 -march=x86-64-v3 -std=c11 -D_GNU_SOURCE -Wall -Wextra -pthread
LDFLAGS = -static -pthread
SOURCES = main.c record.c index.c wal.c net.c

w3: $(SOURCES) w3.h
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $(SOURCES)
