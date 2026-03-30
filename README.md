# ninb - Ni Notebook Helper

CLI for controlling [aostiles.com/code](https://aostiles.com/code) notebooks.

Communicates with the browser over [iroh](https://github.com/n0-computer/iroh) P2P (QUIC via relay). Should be used by LLMs.

## Quick start

```
cargo install --path .
ninb <endpoint-id>
```

Get the endpoint ID by clicking **Connect LLM** in the browser notebook.

## Usage

Reads JSON-RPC from stdin, writes responses to stdout, prints human-readable summaries to stderr.

```bash
# Interactive — type JSON-RPC lines
ninb <endpoint-id>

# Pipe a single command
echo '{"id":1,"method":"list_cells"}' | ninb <endpoint-id>

# Run a Python or marimo file
ninb --run script.py <endpoint-id>

# Upload files before REPL
ninb --upload data.csv <endpoint-id>

# Local mode (no browser, in-process Monty can be used for debugging)
ninb --local
```

## Protocol

JSON-RPC 2.0 over stdin/stdout, one object per line. Send `{"id":1,"method":"help"}` for the full self-describing schema including all methods, params, types, tips, and anti-patterns.

### Methods

| Method | Description |
|--------|-------------|
| `help` | Full API schema (handled locally, no round-trip) |
| `run` | Execute Python code — primary method. Params: `code`, `code_file`, `cell_id`, `index` |
| `list_cells` | All cells with code and outputs |
| `run_all` | Restart and re-run all cells |
| `restart` | Clear state |
| `export` | Export as marimo-compatible `.py` notebook |
| `import` | Import marimo notebook |
| `upload_file` | Upload CSV/Parquet (base64-encoded `data` + `filename`) |
| `get_chart_image` | Export a rendered Plotly chart as PNG (saved to temp file) |
