# demo/Makefile - CLSC end to end: C helpers -> summary -> Rust check.
#
#   make            build everything and run the check
#   make check      compare the output with demo/expected.txt
#   make clean
#
# Needs the Sleepability pass built in a sibling checkout:
#   git clone https://github.com/AnnanyaSood1/sleepability-pass ../sleepability-pass
#   (cd ../sleepability-pass && ./scripts/build.sh)
# or point PLUGIN at the built plugin.
#
# The summary is recomputed only when the C side changes: make rebuilds it only
# when helpers.ll is newer, and the pass itself skips the work when the IR hash
# recorded in the summary matches.

CLANG   ?= clang-18
OPT     ?= opt-18
PLUGIN  ?= ../../sleepability-pass/build/libSleepability.so
GUARD   ?= ../target/debug/guardstate

all: run

../target/debug/guardstate:
	cd .. && cargo build --quiet

helpers.ll: helpers.c
	$(CLANG) -S -emit-llvm -O1 -o $@ $<

helpers.clsc_summary: helpers.ll
	$(OPT) -load-pass-plugin $(PLUGIN) -passes=sleepability -disable-output \
	       -sleepability-summary=$@ $<

output.txt: driver.mir helpers.clsc_summary $(GUARD)
	$(GUARD) driver.mir --summary helpers.clsc_summary > $@

run: output.txt
	@cat output.txt

check: output.txt
	diff -u expected.txt output.txt && echo "demo: PASS"

clean:
	rm -f helpers.ll helpers.clsc_summary output.txt

.PHONY: all run check clean
