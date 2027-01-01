# Example: use awrap as a gated build step in Make.
#
# Run: make docs/api-summary.md
#      make fix.patch

HARNESS ?= pi
PROMPT_DIR ?= prompts

.PHONY: all clean

all: docs/api-summary.md

# Content mode: rebuild summary when sources change, accepting only valid Markdown.
docs/api-summary.md: $(wildcard src/*.rs) $(PROMPT_DIR)/api-summary.md
	@mkdir -p $(dir $@)
	awrap run \
		--harness $(HARNESS) \
		--prompt-file $(PROMPT_DIR)/api-summary.md \
		--gate nonempty 'test -s "$$AWRAP_CANDIDATE"' \
		--gate heading 'head -n 1 "$$AWRAP_CANDIDATE" | grep -q "^# "' \
		--soft-timeout 3m \
		--hard-timeout 10m \
		--max-attempts 3 \
		--out $@ \
		--trace .tmp/api-summary.trace.json \
		-- --no-approve --no-extensions --no-mcp

# Patch mode: produce a verified patch in an isolated worktree.
fix.patch: $(PROMPT_DIR)/fix-task.md
	awrap run \
		--harness $(HARNESS) \
		--mode patch \
		--isolate worktree \
		--prompt-file $< \
		--gate test 'cargo test --locked' \
		--gate clippy 'cargo clippy --all-targets --locked -- -D warnings' \
		--gate-timeout 3m \
		--hard-timeout 20m \
		--max-attempts 4 \
		--out $@ \
		--trace .tmp/fix.trace.json

clean:
	rm -f docs/api-summary.md fix.patch
