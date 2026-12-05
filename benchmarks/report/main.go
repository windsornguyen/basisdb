//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

// Command report prints one markdown table per workload from the raw CSVs
// in a results directory. Every cell ran three times; a table gives the
// median of the runs and, for throughput, the lowest and highest run.
//
//	go run ./report results
package main

import (
	"encoding/csv"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
)

// row is one CSV row by column name.
type row map[string]string

func (r row) float(column string) float64 {
	v, err := strconv.ParseFloat(r[column], 64)
	if err != nil {
		fatalf("column %s holds %q, not a number", column, r[column])
	}
	return v
}

// readCSV returns the rows of path, or none when it does not exist.
func readCSV(path string) []row {
	file, err := os.Open(path)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		fatalf("%v", err)
	}
	defer file.Close()
	// sqlbench and kvload append to the same w3.csv, and kvload's rows
	// carry two more columns, failed_writes and resolved_txns, before the
	// load averages. Every column the tables read comes before them.
	reader := csv.NewReader(file)
	reader.FieldsPerRecord = -1
	records, err := reader.ReadAll()
	if err != nil {
		fatalf("read %s: %v", path, err)
	}
	var rows []row
	for _, record := range records[1:] {
		r := row{}
		for i, name := range records[0][:min(len(records[0]), len(record))] {
			r[name] = record[i]
		}
		rows = append(rows, r)
	}
	return rows
}

// cells groups rows by key, keeping the order keys first appear in.
type cells struct {
	order []string
	rows  map[string][]row
}

func group(rows []row, key func(row) string) cells {
	c := cells{rows: map[string][]row{}}
	for _, r := range rows {
		k := key(r)
		if _, ok := c.rows[k]; !ok {
			c.order = append(c.order, k)
		}
		c.rows[k] = append(c.rows[k], r)
	}
	return c
}

// median is the middle of values, or the mean of the middle two.
func median(values []float64) float64 {
	sorted := slices.Sorted(slices.Values(values))
	n := len(sorted)
	if n%2 == 1 {
		return sorted[n/2]
	}
	return (sorted[n/2-1] + sorted[n/2]) / 2
}

func column(rows []row, f func(row) float64) []float64 {
	values := make([]float64, len(rows))
	for i, r := range rows {
		values[i] = f(r)
	}
	return values
}

// spread renders the median of values and the range of the runs.
func spread(values []float64, format string) string {
	return fmt.Sprintf(format+" ("+format+"–"+format+")", median(values), slices.Min(values), slices.Max(values))
}

func med(values []float64, format string) string {
	return fmt.Sprintf(format, median(values))
}

// embedded names the systems that run in the benchmark's own process, with
// no network hop and no request decoding. Every other system is a server
// reached over a local connection.
var embedded = map[string]bool{"turso": true, "turso-wal": true, "sqlite": true}

// class is "embedded" or "server" for system.
func class(system string) string {
	if embedded[system] {
		return "embedded"
	}
	return "server"
}

// table prints lines under header. Every line starts with its system's
// label, and every row says its class, its nodes, the rows each of its
// transactions writes and that each commit was acknowledged after an
// fsync, which holds for every system here. Embedded rows come before
// server rows, each class in the order the lines came.
func table(header []string, rowsPerTxn string, lines [][]string) {
	slices.SortStableFunc(lines, func(a, b []string) int {
		return strings.Compare(class(strings.Fields(a[0])[0]), class(strings.Fields(b[0])[0]))
	})
	for i, line := range lines {
		system, nodes := strings.Fields(line[0])[0], "1"
		if n, ok := strings.CutPrefix(line[0], system+" ("); ok {
			nodes = strings.Fields(n)[0] + ", replicated"
		}
		lines[i] = append([]string{class(system), system, nodes, rowsPerTxn, "yes"}, line[1:]...)
	}
	header = append([]string{"class", "system", "nodes", "rows written per txn", "acked after fsync"}, header[1:]...)
	fmt.Println("| " + strings.Join(header, " | ") + " |")
	fmt.Println("|" + strings.Repeat("---|", len(header)))
	for _, line := range lines {
		fmt.Println("| " + strings.Join(line, " | ") + " |")
	}
	fmt.Println()
}

// label names a system with its node count when it is replicated.
func label(r row) string {
	if r["nodes"] != "" && r["nodes"] != "1" {
		return r["system"] + " (" + r["nodes"] + " nodes)"
	}
	return r["system"]
}

func ms(us float64) float64 { return us / 1000 }

func main() {
	if len(os.Args) != 2 {
		fatalf("usage: report <results directory>")
	}
	dir := os.Args[1]
	for _, workload := range []struct {
		name string
		run  func(string)
	}{{"W1", w1}, {"W2", w2}, {"W3", w3}, {"W4", w4}, {"W5", w5}} {
		fmt.Printf("## %s\n\n", workload.name)
		workload.run(dir)
	}
}

func w1(dir string) {
	c := group(readCSV(filepath.Join(dir, "w1.csv")), func(r row) string {
		return r["dist"] + "|" + r["clients"] + "|" + label(r)
	})
	var lines [][]string
	for _, k := range c.order {
		rows := c.rows[k]
		lines = append(lines, []string{label(rows[0]), rows[0]["dist"], rows[0]["clients"],
			spread(column(rows, func(r row) float64 { return r.float("ops_per_s") }), "%.0f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p50_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p99_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return r.float("retries_per_op") }), "%.2f"),
			checks(rows)})
	}
	table([]string{"system", "keys", "clients", "commits/s", "p50 ms", "p99 ms", "retries/op", "sum check"}, "1", lines)
}

// checks is "ok" when every run's correctness check passed.
func checks(rows []row) string {
	for _, r := range rows {
		if r["check"] != "ok" {
			return r["check"]
		}
	}
	return "ok"
}

func w2(dir string) {
	c := group(readCSV(filepath.Join(dir, "w2.csv")), func(r row) string { return r["attempts"] + "|" + label(r) })
	var lines [][]string
	for _, k := range c.order {
		rows := c.rows[k]
		lines = append(lines, []string{label(rows[0]), rows[0]["attempts"],
			spread(column(rows, func(r row) float64 { return r.float("rounds_per_s") }), "%.0f"),
			med(column(rows, func(r row) float64 { return r.float("rounds") }), "%.0f"),
			spread(column(rows, func(r row) float64 { return r.float("anomalies_per_10k") }), "%.0f"),
			med(column(rows, func(r row) float64 { return r.float("conflicts") / r.float("rounds") }), "%.2f")})
	}
	table([]string{"system", "attempts", "rounds/s", "rounds", "anomalies per 10k rounds", "retries/round"}, "1", lines)
}

func w3(dir string) {
	rows := readCSV(filepath.Join(dir, "w3.csv"))
	for _, engine := range []string{"turso", "turso-wal", "sqlite"} {
		paths, _ := filepath.Glob(filepath.Join(dir, "w3-harness", engine, "*-result.csv"))
		for _, path := range paths {
			for _, r := range readCSV(path) {
				rows = append(rows, row{"system": engine, "nodes": "1", "clients": r["connections"],
					"ops_per_s": r["transactions_per_s"], "p50_us": us(r["p50_ms"]), "p99_us": us(r["p99_ms"]),
					"retries_per_op": strconv.FormatFloat(r.float("restarts")/r.float("transactions"), 'f', 4, 64)})
			}
		}
	}
	c := group(rows, func(r row) string { return r["clients"] + "|" + label(r) })
	slices.SortStableFunc(c.order, func(a, b string) int {
		ca, _ := strconv.Atoi(strings.Split(a, "|")[0])
		cb, _ := strconv.Atoi(strings.Split(b, "|")[0])
		return ca - cb
	})
	var lines [][]string
	for _, k := range c.order {
		rows := c.rows[k]
		lines = append(lines, []string{label(rows[0]), rows[0]["clients"],
			spread(column(rows, func(r row) float64 { return r.float("ops_per_s") }), "%.0f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p50_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p99_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return r.float("retries_per_op") }), "%.2f")})
	}
	table([]string{"system", "connections", "txn/s", "p50 ms", "p99 ms", "retries/op"}, "100", lines)
	floor(dir)
}

// floor prints the client-server floor under W3's server rows.
func floor(dir string) {
	c := group(readCSV(filepath.Join(dir, "w3-floor.csv")), func(r row) string { return label(r) + "|" + r["op"] })
	var lines [][]string
	for _, k := range c.order {
		rows := c.rows[k]
		lines = append(lines, []string{label(rows[0]), rows[0]["op"],
			med(column(rows, func(r row) float64 { return ms(r.float("p50_us")) }), "%.3f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p99_us")) }), "%.3f"),
			spread(column(rows, func(r row) float64 { return r.float("ops_per_s") }), "%.0f")})
	}
	table([]string{"system", "call", "p50 ms", "p99 ms", "calls/s, 1 client"}, "0", lines)
}

func us(milliseconds string) string {
	v, err := strconv.ParseFloat(milliseconds, 64)
	if err != nil {
		fatalf("%q is not a number of milliseconds", milliseconds)
	}
	return strconv.FormatFloat(v*1000, 'f', 0, 64)
}

func w4(dir string) {
	c := group(readCSV(filepath.Join(dir, "w4.csv")), label)
	var lines [][]string
	for _, k := range c.order {
		rows := c.rows[k]
		lines = append(lines, []string{label(rows[0]), rows[0]["clients"],
			spread(column(rows, func(r row) float64 { return r.float("ops_per_s") }), "%.0f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p50_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p99_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return ms(r.float("p999_us")) }), "%.2f"),
			med(column(rows, func(r row) float64 { return r.float("retries_per_op") }), "%.2f"),
			med(column(rows, func(r row) float64 { return r.float("max_rss_kib") / 1024 / 1024 }), "%.1f")})
	}
	table([]string{"system", "connections", "txn/s", "p50 ms", "p99 ms", "p99.9 ms", "retries/op",
		"peak RSS GiB (largest node)"}, "100", lines)
}

func w5(dir string) {
	var lines [][]string
	kv := group(readCSV(filepath.Join(dir, "w5-kv.csv")), label)
	for _, k := range kv.order {
		rows := kv.rows[k]
		lines = append(lines, []string{label(rows[0]), "leader SIGKILLed, survivors elect",
			med(column(rows, func(r row) float64 { return r.float("acked_rows") }), "%.0f"),
			sum(rows, "lost_rows"), spread(column(rows, func(r row) float64 { return r.float("resume_s") }), "%.2f")})
	}
	sql := group(readCSV(filepath.Join(dir, "w5-sql.csv")), label)
	for _, k := range sql.order {
		rows := sql.rows[k]
		lines = append(lines, []string{label(rows[0]), "process SIGKILLed, restarted",
			med(column(rows, func(r row) float64 { return r.float("acked_rows") }), "%.0f"),
			sum(rows, "lost_rows"), spread(column(rows, func(r row) float64 { return r.float("resume_s") }), "%.2f")})
	}
	table([]string{"system", "fault", "acknowledged rows per run", "acknowledged rows lost (all runs)",
		"seconds until writes resume"}, "100", lines)
}

// sum totals column name over every run.
func sum(rows []row, name string) string {
	var total float64
	for _, r := range rows {
		total += r.float(name)
	}
	return fmt.Sprintf("%.0f", total)
}

func fatalf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "error: "+format+"\n", args...)
	os.Exit(1)
}
