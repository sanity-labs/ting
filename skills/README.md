# Authoring Ting guides

Write for an agent with a job to finish. Name the action and its target in the heading. Start with the prerequisite or check that determines what to do next. Include a short working sequence, a way to verify success and the recovery step for the likely failure. Keep a complete path through the task on one page. Reserve cross-links for optional branches.

Use Clap for syntax and concise flag descriptions. Use a skill for a task that spans commands or depends on rules such as recipient selection. Agents should be able to read one topic in isolation.

1. Add `topics/<slug>.md`. Use a short first-level heading. It becomes the title in every index and in `--help`. Put the most useful action first. Aim for about 1 KiB per topic.
2. Register the slug in `topics!` and place it in one or both ordered lists in `Audience::topics` in [src/lib.rs](src/lib.rs). Keep existing slugs stable. Edit [root](root) only when the starting workflow changes.
3. Write runnable examples in fenced `sh` blocks. Use one command per line, realistic sample IDs and no secrets. The parser tests handle shell quoting and a trailing input redirect. They never execute examples.
4. Run `cargo test --locked`, `cargo build --locked` and `python3 tests/e2e.py`. Inspect `ting skill`, `tingd skill` and the affected help screens. Parser checks catch syntax drift. Review behavior and service limits when changing the corresponding code.

Both binaries compile the files in with `include_str!`. Rebuild after edits. A standalone binary carries its own release's guides. The HTTP API serves the running daemon's version.

Use `skill --list` for all titles on any surface. With `--json` this matches `GET /v1/skills`. Test discovery with a short phrase via `ting skill --find "message flags"`. Keyword search considers all titles, subheadings, slugs and text. When model access is configured, `ting skill -q QUESTION --in TING` ranks the daemon catalog using one binary Decision score per article. Inside Bashkit use `decide --skills -q QUESTION`. Both return one full guide and a shortlist. JSON returns ranked `items` with Markdown on the first hit. Keyword `score` is relative. Model `relevance` estimates usefulness on a 0–1 scale.

## Discovery contract

- `skill --json` returns `intro` and `items` for the binary's audience. Each item has `topic`, `title` and `uri`. `skill <topic> --json` adds `markdown` to one item. Plain text prints the Markdown unchanged.
- The daemon's authenticated `GET /v1/skills` returns all `items`. `GET /v1/skills/{topic}` returns the same document as the CLI. Unknown topics return 404.
- `ting mcp` and `tingd mcp` serve [MCP resources](https://modelcontextprotocol.io/specification/2026-07-28/server/resources) over stdio. Both [stateless discovery and legacy initialization](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning) include the corresponding introduction. `resources/list` follows the local index. `resources/read` accepts `ting://skills/<slug>` and returns `text/markdown`. Guides work offline. Only `ting mcp --queries` also advertises the authenticated `ting_query` tool.
- Listing is for discovery only. Both binaries accept every registered slug. Keep operational secrets and deployment-specific values out of guides.
