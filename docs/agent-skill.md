# AI Agent Skill Installation & Architecture

GEHi ships a strict **4-tier progressive-disclosure** Agent Skill ([`skills/gehi/`](../skills/gehi/)) conforming to the [`agentskills.io`](https://agentskills.io) open standard, plus native Claude Code plugin manifests ([`.claude-plugin/`](../.claude-plugin/)).

## One-Sentence Install (Any AI Coding Agent)

Tell your agent (Claude Code, Codex, Cursor, Antigravity, Windsurf, OpenCode, Cline, etc.):

> *"Install this skill: https://github.com/P-Coke/GEHi"*

### Agent-Executable Install Protocol

1. **Install the skill folder (`skills/gehi/`)** using one of:
   - **Universal (`npx skills`, recommended — 40+ agents)**:
     ```bash
     npx skills add P-Coke/GEHi -g
     ```
   - **Claude Code native plugin marketplace**:
     ```text
     /plugin marketplace add P-Coke/GEHi
     /plugin install gehi@gehi
     ```
   - **Zero-Node fallback** (`git sparse-checkout` into the target agent's skills directory):
     ```bash
     git clone --depth 1 --filter=blob:none --sparse https://github.com/P-Coke/GEHi.git /tmp/gehi-skill && \
       git -C /tmp/gehi-skill sparse-checkout set skills/gehi
     ```
     Copy `/tmp/gehi-skill/skills/gehi` to:
     - Project-local (multi-agent): `.agents/skills/gehi`
     - Claude Code: `~/.claude/skills/gehi`
     - Codex: `~/.codex/skills/gehi`
     - Cursor: `~/.cursor/skills/gehi`
     - Antigravity: `~/.gemini/config/skills/gehi`
2. **Bootstrap the `gehi` CLI binary** (zero Python environment pollution; verifies `SHA256SUMS.txt`):
   ```bash
   python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
   ```
   - If `cli.in_path` is `false` in the JSON output, invoke `cli.path` directly in the current session.
   - Only install the Python SDK (`python <installed-skill-dir>/scripts/ensure_gehi.py --install python` or `pip install gehi` inside a venv) when a task requires NumPy, GeoPandas, or custom Python scripts.
   - If Python is unavailable, download the platform archive directly from [GitHub Releases](https://github.com/P-Coke/GEHi/releases).

## 4-Tier Progressive Disclosure Layout

| Tier | Path | Loaded When | Purpose |
| :--- | :--- | :--- | :--- |
| **L0** | `skills/gehi/SKILL.md` frontmatter | Always (~60 tokens) | Discovery & negative triggers (excludes Sentinel-2/Landsat/DEM/OSM) |
| **L1** | `skills/gehi/SKILL.md` body | On activation (~41 lines / ~1.8 KB) | Preflight, 7-row task router, 5 hard guardrails (CI size-gated) |
| **L2** | `skills/gehi/references/` & `assets/` | On demand (0 tokens until read) | Detailed CLI/SDK/workflow/troubleshooting docs & schema-validated templates |
| **L3** | `skills/gehi/scripts/` | Executed directly (0 source tokens) | Pure-stdlib `ensure_gehi.py` bootstrapper & `summarize_catalog.py` token-saving summarizer |
