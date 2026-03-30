use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use iroh::{Endpoint, EndpointId};
use iroh::endpoint::presets;
use monty::{MontyObject, MontyRepl, MontyRun, NoLimitTracker, PrintWriter};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

const NOTEBOOK_ALPN: &[u8] = b"notebook/1";

#[derive(Parser)]
#[command(
    name = "ninb",
    about = "Remote notebook control via iroh P2P. Runs Python (Monty) with DuckDB SQL and Plotly charts.",
    after_help = r#"JSON-RPC methods (pipe via stdin, one JSON object per line):
  help                              Full method schema with params and types
  run {"code":"..."} or {code_file} Execute Python code (primary method)
  list_cells                        List all cells with code and outputs
  run_all                           Restart REPL and run all cells
  restart                           Clear state and cells
  export                            Export as marimo notebook
  import {"marimo":"..."}           Import marimo notebook
  upload_file {"filename","data"}   Upload CSV/Parquet (data is base64)
  get_chart_image {"index":0}       Export rendered chart as PNG file

Send {"id":1,"method":"help"} for full schema."#
)]
struct Args {
    /// EndpointId of the browser notebook to connect to
    endpoint_id: Option<String>,

    /// Run a local notebook (no browser connection)
    #[arg(long)]
    local: bool,

    /// Upload file(s) before reading stdin (connect mode only)
    #[arg(long, value_name = "FILE")]
    upload: Vec<std::path::PathBuf>,

    /// Execute a .py or marimo file, then exit (connect mode only)
    #[arg(long, value_name = "FILE")]
    run: Option<std::path::PathBuf>,
}

// --- Cell model ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cell {
    id: String,
    code: String,
    output: Option<CellOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CellOutput {
    stdout: String,
    result: String,
    error: Option<String>,
}

// --- Notebook state (local mode) ---

struct Notebook {
    cells: Vec<Cell>,
    repl: MontyRepl<NoLimitTracker>,
    next_id: usize,
}

impl Notebook {
    fn new() -> Self {
        Self {
            cells: vec![Cell {
                id: "cell-1".to_owned(),
                code: String::new(),
                output: None,
            }],
            repl: MontyRepl::new("notebook", NoLimitTracker),
            next_id: 2,
        }
    }

    fn list_cells(&self) -> Vec<Cell> {
        self.cells.clone()
    }

    fn get_cell(&self, cell_id: &str) -> Option<Cell> {
        self.cells.iter().find(|c| c.id == cell_id).cloned()
    }

    fn set_cell(&mut self, cell_id: &str, code: &str) -> bool {
        if let Some(cell) = self.cells.iter_mut().find(|c| c.id == cell_id) {
            cell.code = code.to_owned();
            true
        } else {
            false
        }
    }

    fn add_cell(&mut self, code: &str) -> String {
        let id = format!("cell-{}", self.next_id);
        self.next_id += 1;
        self.cells.push(Cell {
            id: id.clone(),
            code: code.to_owned(),
            output: None,
        });
        id
    }

    fn delete_cell(&mut self, cell_id: &str) -> bool {
        let len = self.cells.len();
        self.cells.retain(|c| c.id != cell_id);
        self.cells.len() < len
    }

    fn run_cell(&mut self, cell_id: &str) -> Option<CellOutput> {
        let code = self.cells.iter().find(|c| c.id == cell_id)?.code.clone();
        let output = self.execute(&code);
        if let Some(cell) = self.cells.iter_mut().find(|c| c.id == cell_id) {
            cell.output = Some(output.clone());
        }
        Some(output)
    }

    fn run_all(&mut self) -> Vec<CellOutput> {
        self.repl = MontyRepl::new("notebook", NoLimitTracker);
        let codes: Vec<(String, String)> = self
            .cells
            .iter()
            .map(|c| (c.id.clone(), c.code.clone()))
            .collect();
        let mut outputs = Vec::new();
        for (id, code) in &codes {
            let output = self.execute(code);
            if let Some(cell) = self.cells.iter_mut().find(|c| &c.id == id) {
                cell.output = Some(output.clone());
            }
            outputs.push(output);
        }
        outputs
    }

    fn restart(&mut self) {
        self.repl = MontyRepl::new("notebook", NoLimitTracker);
        for cell in &mut self.cells {
            cell.output = None;
        }
    }

    fn export(&self) -> String {
        let mut lines = vec![
            "# ninb export".to_owned(),
            "import marimo".to_owned(),
            String::new(),
            "__generated_with = \"0.11.17\"".to_owned(),
            "app = marimo.App()".to_owned(),
        ];
        for (i, cell) in self.cells.iter().enumerate() {
            if cell.code.trim().is_empty() {
                continue;
            }
            let indented: String = cell
                .code
                .lines()
                .map(|l| format!("    {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            lines.push(String::new());
            lines.push(String::new());
            lines.push("@app.cell".to_owned());
            lines.push(format!("def cell_{}():", i + 1));
            lines.push(indented);
            lines.push("    return ()".to_owned());
        }
        lines.push(String::new());
        lines.push(String::new());
        lines.push("if __name__ == \"__main__\":".to_owned());
        lines.push("    app.run()".to_owned());
        lines.push(String::new());
        lines.join("\n")
    }

    fn import_marimo(&mut self, text: &str) {
        let cells = parse_marimo(text);
        if cells.is_empty() {
            return;
        }
        self.repl = MontyRepl::new("notebook", NoLimitTracker);
        self.cells.clear();
        self.next_id = 1;
        for code in cells {
            self.add_cell(&code);
        }
    }

    fn execute(&mut self, code: &str) -> CellOutput {
        if code.trim().is_empty() {
            return CellOutput {
                stdout: String::new(),
                result: String::new(),
                error: None,
            };
        }
        let mut stdout = String::new();
        match self
            .repl
            .feed_run(code, vec![], PrintWriter::Collect(&mut stdout))
        {
            Ok(value) => {
                let result = match value {
                    MontyObject::None => String::new(),
                    other => format!("{other}"),
                };
                CellOutput {
                    stdout,
                    result,
                    error: None,
                }
            }
            Err(e) => CellOutput {
                stdout,
                result: String::new(),
                error: Some(format!("{e}")),
            },
        }
    }
}

fn parse_marimo(text: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let chunks: Vec<&str> = text.split("@app.cell").collect();
    for chunk in chunks.iter().skip(1) {
        let lines: Vec<&str> = chunk.lines().collect();
        let mut start = 0;
        for (j, line) in lines.iter().enumerate() {
            if line.trim().starts_with("def ") {
                start = j + 1;
                break;
            }
        }
        let mut body = Vec::new();
        for line in lines.iter().skip(start) {
            if line.trim().starts_with("return ") {
                break;
            }
            let stripped = if line.starts_with("    ") {
                &line[4..]
            } else {
                line
            };
            body.push(stripped.to_owned());
        }
        while body.last().is_some_and(|l| l.trim().is_empty()) {
            body.pop();
        }
        if !body.is_empty() {
            cells.push(body.join("\n"));
        }
    }
    cells
}

/// Validate Python syntax locally using Monty's parser.
/// Returns Ok(()) if valid, Err(message) if invalid.
fn validate_python(code: &str) -> Result<(), String> {
    match MontyRun::new(code.to_owned(), "__check__", vec![]) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{e}")),
    }
}

// --- JSON-RPC ---

#[derive(Deserialize, Serialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Serialize)]
struct Response {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
}

/// Build a structured error with code, message, method, and suggestion.
fn structured_error(code: &str, message: &str, method: &str, suggestion: &str) -> serde_json::Value {
    serde_json::json!({
        "code": code,
        "message": message,
        "method": method,
        "suggestion": suggestion,
    })
}

/// Build the full help schema.
fn build_help_schema() -> serde_json::Value {
    serde_json::json!({
        "name": "ninb",
        "description": "Remote notebook control via iroh P2P. Runs Python (Monty v0.0.9) with DuckDB SQL and Plotly charts in a browser.",
        "protocol": "JSON-RPC over stdin/stdout. One JSON object per line. Request: {\"id\":N,\"method\":\"name\",\"params\":{...}}",
        "methods": {
            "help": {
                "description": "Returns this schema. Call first to discover the API.",
                "params": {}
            },
            "run": {
                "description": "Execute Python code. Creates a new cell or updates existing. The primary method — use this for most operations.",
                "params": {
                    "code": {"type": "string", "description": "Python code to execute"},
                    "code_file": {"type": "string", "description": "Path to .py file (CLI reads it, avoids JSON escaping). CLI-side only."},
                    "cell_id": {"type": "string", "description": "Run an existing cell (optionally update code first)"},
                    "index": {"type": "integer", "description": "Cell index (0-based), alternative to cell_id"}
                },
                "returns": "{cell_id, index, code, stdout, result, error, charts, inputs}"
            },
            "list_cells": {
                "description": "Get all cells with code and outputs. Use this to understand current notebook state.",
                "params": {},
                "returns": "[{cell_id, index, code, output: {stdout, result, error, charts, inputs} | null}]"
            },
            "get_cell": {
                "description": "Get a single cell by ID or index.",
                "params": {"cell_id": {"type": "string"}, "index": {"type": "integer"}},
                "returns": "{cell_id, index, code, output}"
            },
            "set_cell": {
                "description": "Update cell code without executing.",
                "params": {"cell_id": {"type": "string"}, "index": {"type": "integer"}, "code": {"type": "string"}},
                "returns": "{ok, cell_id}"
            },
            "add_cell": {
                "description": "Add a new cell.",
                "params": {"code": {"type": "string"}},
                "returns": "{cell_id, index}"
            },
            "delete_cell": {
                "description": "Remove a cell.",
                "params": {"cell_id": {"type": "string"}, "index": {"type": "integer"}},
                "returns": "{ok}"
            },
            "run_cell": {
                "description": "Execute an existing cell (must already have code).",
                "params": {"cell_id": {"type": "string"}, "index": {"type": "integer"}},
                "returns": "{cell_id, index, code, stdout, result, error, charts, inputs}"
            },
            "run_all": {
                "description": "Restart REPL and execute all cells in order.",
                "params": {},
                "returns": "[{cell_id, index, code, stdout, result, error, charts}]"
            },
            "restart": {
                "description": "Clear all state (REPL, DuckDB tables, cells) and start fresh.",
                "params": {},
                "returns": "{ok}"
            },
            "export": {
                "description": "Export notebook as marimo .py format.",
                "params": {},
                "returns": "{marimo: string}"
            },
            "import": {
                "description": "Replace notebook with marimo .py content. Clears existing cells.",
                "params": {"marimo": {"type": "string", "description": "Marimo Python notebook content"}},
                "returns": "{ok, cells: number}"
            },
            "upload_file": {
                "description": "Upload a file (CSV/Parquet/JSON) to the browser. Query it with duckdb.sql(\"SELECT * FROM 'filename'\").",
                "params": {
                    "filename": {"type": "string", "description": "File name (e.g. 'data.csv')"},
                    "data": {"type": "string", "description": "Base64-encoded file contents"}
                },
                "returns": "{ok, filename}"
            },
            "get_chart_image": {
                "description": "Export a rendered Plotly chart as a PNG file.",
                "params": {
                    "cell_id": {"type": "string"}, "index": {"type": "integer"},
                    "chart_index": {"type": "integer", "default": 0},
                    "format": {"type": "string", "default": "png"},
                    "width": {"type": "integer"}, "height": {"type": "integer"}
                },
                "returns": "{image: '/path/to/file.png'} — CLI saves to temp file"
            }
        },
        "available_python_modules": {
            "duckdb": {
                "description": "SQL analytics engine (DuckDB WASM in browser)",
                "api": {
                    "duckdb.sql(query)": "Run SELECT, returns DuckDBResult with .columns, .dtypes, .schema, .row_count, .fetchall(), .fetchone()",
                    "duckdb.execute(stmt)": "Run DDL (CREATE TABLE, INSERT, etc.), returns None"
                }
            },
            "plotly": {
                "description": "Interactive charts (Plotly.js in browser)",
                "api": {
                    "plotly.show(spec)": "Render chart. spec = {\"data\": [{\"type\": \"bar\", \"x\": [...], \"y\": [...]}], \"layout\": {\"title\": \"...\"}}"
                },
                "important": "Extract data into variables BEFORE plotly.show() — don't use list comprehensions inside the spec dict."
            },
            "mo": {
                "description": "UI inputs — returns object with .value attribute",
                "api": {
                    "mo.text(label=, value=, placeholder=)": "Text input",
                    "mo.slider(start=, stop=, step=, value=, label=)": "Range slider",
                    "mo.dropdown(options=[], value=, label=)": "Select dropdown",
                    "mo.checkbox(label=)": "Boolean toggle",
                    "mo.number(start=, stop=, step=, value=, label=)": "Numeric input"
                },
                "important": "Re-run the cell to pick up changed input values."
            },
            "json": "Built-in: json.loads(), json.dumps()",
            "datetime": "Built-in: datetime, date, timedelta",
            "re": "Built-in: regular expressions",
            "math": "Built-in: math functions"
        },
        "tips": [
            "Use 'run' with 'code' for most operations — it creates cells and executes in one call.",
            "Use 'code_file' param to avoid JSON string escaping — write Python to a temp file and reference the path.",
            "Use triple-quoted strings for SQL: duckdb.sql(\"\"\"SELECT ...\"\"\")",
            "DuckDB in browser can't fetch remote URLs (CORS). Upload CSVs with upload_file first.",
            "Cells share a persistent REPL — variables defined in one cell are available in later cells.",
            "get_chart_image saves charts to temp PNG files — the response contains the file path, not base64."
        ],
        "anti_patterns": [
            "Don't embed multi-line Python in JSON strings — use code_file instead.",
            "Don't use single quotes for DuckDB table names — use double quotes: FROM \"file.csv\"",
            "Don't forget to upload_file before querying CSV files.",
            "Don't put list comprehensions inside plotly.show() spec dicts — extract to variables first."
        ]
    })
}

/// Resolve cell_id from params (supports cell_id or index).
fn resolve_cell(notebook: &Notebook, params: &serde_json::Value) -> Option<String> {
    if let Some(id) = params["cell_id"].as_str() {
        if notebook.cells.iter().any(|c| c.id == id) {
            return Some(id.to_owned());
        }
    }
    if let Some(idx) = params["index"].as_u64() {
        return notebook.cells.get(idx as usize).map(|c| c.id.clone());
    }
    None
}

fn handle_local_request(notebook: &mut Notebook, req: &Request) -> Response {
    let method = req.method.as_str();
    let result = match method {
        "help" => Ok(build_help_schema()),
        "run" => {
            let cell_id = resolve_cell(notebook, &req.params).map(|s| s.to_owned());
            let code_param = req.params["code"].as_str();

            if let Some(cell_id) = cell_id {
                // Existing cell — optionally update code, then run
                let code = match code_param {
                    Some(c) => c.to_owned(),
                    None => notebook.cells.iter().find(|c| c.id == cell_id).map(|c| c.code.clone()).unwrap_or_default(),
                };
                if code_param.is_some() {
                    notebook.set_cell(&cell_id, &code);
                }
                let idx = notebook.cells.iter().position(|c| c.id == cell_id).unwrap_or(0);
                match notebook.run_cell(&cell_id) {
                    Some(output) => {
                        let mut val = serde_json::to_value(output).unwrap();
                        val["cell_id"] = serde_json::json!(cell_id);
                        val["index"] = serde_json::json!(idx);
                        val["code"] = serde_json::json!(code);
                        Ok(val)
                    }
                    None => Err("Cell not found".to_owned()),
                }
            } else if let Some(code) = code_param {
                // Reuse first empty cell, or create new
                let id = notebook.cells.iter().find(|c| c.code.trim().is_empty()).map(|c| c.id.clone());
                let id = if let Some(id) = id {
                    notebook.set_cell(&id, code);
                    id
                } else {
                    notebook.add_cell(code)
                };
                let idx = notebook.cells.iter().position(|c| c.id == id).unwrap_or(0);
                match notebook.run_cell(&id) {
                    Some(output) => {
                        let mut val = serde_json::to_value(output).unwrap();
                        val["cell_id"] = serde_json::json!(id);
                        val["index"] = serde_json::json!(idx);
                        val["code"] = serde_json::json!(code);
                        Ok(val)
                    }
                    None => Err("Failed to run cell".to_owned()),
                }
            } else {
                Err("Provide code or cell_id/index".to_owned())
            }
        }
        "list_cells" => {
            let cells: Vec<serde_json::Value> = notebook.cells.iter().enumerate().map(|(i, c)| {
                serde_json::json!({"cell_id": c.id, "index": i, "code": c.code})
            }).collect();
            Ok(serde_json::Value::Array(cells))
        }
        "get_cell" => {
            let cell_id = resolve_cell(notebook, &req.params);
            match cell_id.and_then(|id| notebook.get_cell(&id).map(|c| (id, c))) {
                Some((id, cell)) => {
                    let idx = notebook.cells.iter().position(|c| c.id == id).unwrap_or(0);
                    Ok(serde_json::json!({"cell_id": id, "index": idx, "code": cell.code}))
                }
                None => Err("Cell not found".to_owned()),
            }
        }
        "set_cell" => {
            let cell_id = resolve_cell(notebook, &req.params).map(|s| s.to_owned());
            let code = req.params["code"].as_str().unwrap_or("");
            match cell_id {
                Some(id) if notebook.set_cell(&id, code) => Ok(serde_json::json!({"ok": true, "cell_id": id})),
                _ => Err("Cell not found".to_owned()),
            }
        }
        "add_cell" => {
            let code = req.params["code"].as_str().unwrap_or("");
            let id = notebook.add_cell(code);
            let idx = notebook.cells.iter().position(|c| c.id == id).unwrap_or(0);
            Ok(serde_json::json!({"cell_id": id, "index": idx}))
        }
        "delete_cell" => {
            let cell_id = resolve_cell(notebook, &req.params).map(|s| s.to_owned());
            match cell_id {
                Some(id) if notebook.delete_cell(&id) => Ok(serde_json::json!({"ok": true})),
                _ => Err("Cell not found".to_owned()),
            }
        }
        "run_cell" => {
            let cell_id = resolve_cell(notebook, &req.params).map(|s| s.to_owned());
            match cell_id.and_then(|id| {
                let idx = notebook.cells.iter().position(|c| c.id == id).unwrap_or(0);
                let code = notebook.cells.iter().find(|c| c.id == id).map(|c| c.code.clone()).unwrap_or_default();
                notebook.run_cell(&id).map(|o| (id, idx, code, o))
            }) {
                Some((id, idx, code, output)) => {
                    let mut val = serde_json::to_value(output).unwrap();
                    val["cell_id"] = serde_json::json!(id);
                    val["index"] = serde_json::json!(idx);
                    val["code"] = serde_json::json!(code);
                    Ok(val)
                }
                None => Err("Cell not found".to_owned()),
            }
        }
        "run_all" => {
            let results: Vec<serde_json::Value> = notebook.run_all().into_iter().enumerate().map(|(i, output)| {
                let id = notebook.cells.get(i).map(|c| c.id.as_str()).unwrap_or("");
                let code = notebook.cells.get(i).map(|c| c.code.as_str()).unwrap_or("");
                let mut val = serde_json::to_value(output).unwrap();
                val["cell_id"] = serde_json::json!(id);
                val["index"] = serde_json::json!(i);
                val["code"] = serde_json::json!(code);
                val
            }).collect();
            Ok(serde_json::Value::Array(results))
        }
        "restart" => {
            notebook.restart();
            Ok(serde_json::json!({"ok": true}))
        }
        "export" => {
            let marimo = notebook.export();
            Ok(serde_json::json!({"marimo": marimo}))
        }
        "import" => {
            let marimo = req.params["marimo"].as_str().unwrap_or("");
            notebook.import_marimo(marimo);
            Ok(serde_json::json!({"ok": true, "cells": notebook.list_cells().len()}))
        }
        _ => Err(format!("Unknown method: {}", req.method)),
    };

    match result {
        Ok(val) => Response {
            id: req.id,
            result: Some(val),
            error: None,
        },
        Err(msg) => {
            // Convert string errors to structured errors
            let (code, suggestion) = if msg.contains("not found") {
                ("CELL_NOT_FOUND", "Use list_cells to see available cells and their indices.")
            } else if msg.contains("Unknown method") {
                ("UNKNOWN_METHOD", "Send {\"method\":\"help\"} for available methods.")
            } else if msg.contains("code or cell_id") {
                ("MISSING_PARAMS", "Provide 'code' (Python string) or 'cell_id'/'index' to identify a cell.")
            } else {
                ("ERROR", "")
            };
            Response {
                id: req.id,
                result: None,
                error: Some(structured_error(code, &msg, method, suggestion)),
            }
        }
    }
}

// --- Main ---

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter("ninb=info,iroh=warn")
        .init();

    if args.local {
        run_local().await
    } else if let Some(endpoint_id) = args.endpoint_id {
        run_connect(&endpoint_id, &args.upload, args.run.as_deref()).await
    } else {
        eprintln!("Usage: ninb <endpoint-id>");
        eprintln!("       ninb --local");
        std::process::exit(1);
    }
}

/// Process a JSON-RPC response: save images, strip charts, echo stdout, print summary.
async fn process_response(response_str: &str, req_id: u64) -> String {
    use base64::Engine;

    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(response_str) else {
        return response_str.to_owned();
    };

    let Some(result) = json.get_mut("result") else {
        return serde_json::to_string(&json).unwrap_or_else(|_| response_str.to_owned());
    };

    // Save base64 images to temp files
    if let Some(image_data) = result.get("image").and_then(|i| i.as_str()).map(|s| s.to_owned()) {
        if let Some(b64) = image_data
            .strip_prefix("data:image/png;base64,")
            .or_else(|| image_data.strip_prefix("data:image/jpeg;base64,"))
        {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                let ext = if image_data.starts_with("data:image/png") { "png" } else { "jpeg" };
                let path = std::env::temp_dir().join(format!("notebook-chart-{req_id}.{ext}"));
                if let Ok(()) = tokio::fs::write(&path, &bytes).await {
                    result["image"] = serde_json::json!(path.display().to_string());
                }
            }
        }
    }

    // Helper: process a single cell result (strip charts, print summary)
    fn summarize_cell(r: &mut serde_json::Value) {
        // Strip chart data → count
        if let Some(count) = r.get("charts").and_then(|c| c.as_array()).map(|c| c.len()) {
            if count > 0 {
                r["charts"] = serde_json::json!(count);
            }
        }

        let cell_id = r.get("cell_id").and_then(|c| c.as_str()).unwrap_or("");
        let error = r.get("error").and_then(|e| e.as_str()).map(|s| s.to_owned());
        let stdout_text = r.get("stdout").and_then(|s| s.as_str()).unwrap_or("");
        let chart_count = r.get("charts").and_then(|c| c.as_u64()).unwrap_or(0);

        if let Some(err) = &error {
            let last_line = err.lines().last().unwrap_or(err);
            eprintln!("  \x1b[31m✗\x1b[0m [{cell_id}] {last_line}");
        } else if !cell_id.is_empty() {
            let mut parts = vec![];
            if !stdout_text.is_empty() {
                parts.push(format!("stdout={}b", stdout_text.len()));
            }
            if chart_count > 0 {
                parts.push(format!("charts={chart_count}"));
            }
            let detail = if parts.is_empty() { "ok".to_owned() } else { parts.join(" ") };
            eprintln!("  \x1b[32m✓\x1b[0m [{cell_id}] {detail}");
        }

        // Echo stdout to stderr
        if !stdout_text.is_empty() {
            eprint!("{stdout_text}");
            if !stdout_text.ends_with('\n') {
                eprintln!();
            }
        }
    }

    // Single cell result
    if result.get("cell_id").is_some() {
        summarize_cell(result);
    }
    // Image result
    else if let Some(img) = result.get("image").and_then(|i| i.as_str()) {
        eprintln!("  \x1b[32m✓\x1b[0m chart → {img}");
    }
    // Array result (list_cells or run_all)
    else if result.is_array() {
        if let Some(arr) = result.as_array_mut() {
            // Check if this is list_cells (has "code" field) or run_all (has "stdout")
            let is_cell_list = arr.first().is_some_and(|r| r.get("code").is_some() && r.get("stdout").is_none());

            if is_cell_list {
                // Compact list_cells summary
                for item in arr.iter() {
                    let idx = item.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                    let cell_id = item.get("cell_id").and_then(|c| c.as_str()).unwrap_or("?");
                    let code = item.get("code").and_then(|c| c.as_str()).unwrap_or("");
                    let first_line = code.lines().next().unwrap_or("");
                    let truncated = if first_line.len() > 40 {
                        format!("{}...", &first_line[..40])
                    } else {
                        first_line.to_owned()
                    };

                    // Check output status
                    let status = if let Some(output) = item.get("output") {
                        if output.is_null() {
                            "\x1b[33m○\x1b[0m not run".to_owned()
                        } else if output.get("error").and_then(|e| e.as_str()).is_some() {
                            "\x1b[31m✗\x1b[0m error".to_owned()
                        } else {
                            let stdout_len = output.get("stdout").and_then(|s| s.as_str()).map(|s| s.len()).unwrap_or(0);
                            let charts = output.get("charts").and_then(|c| c.as_array()).map(|c| c.len()).unwrap_or(0);
                            let mut p = vec![];
                            if stdout_len > 0 { p.push(format!("stdout={stdout_len}b")); }
                            if charts > 0 { p.push(format!("charts={charts}")); }
                            format!("\x1b[32m✓\x1b[0m {}", if p.is_empty() { "ok".to_owned() } else { p.join(" ") })
                        }
                    } else {
                        "\x1b[33m○\x1b[0m".to_owned()
                    };

                    eprintln!("  [{idx}] {cell_id:<12} | {truncated:<42} {status}");
                }
            } else {
                // run_all: summarize each cell
                for item in arr.iter_mut() {
                    summarize_cell(item);
                }
            }
        }
    }
    // Other (ok, error, etc.)
    else if let Some(err) = result.get("error").and_then(|e| e.as_str()) {
        eprintln!("  \x1b[31m✗\x1b[0m {err}");
    }

    serde_json::to_string(&json).unwrap_or_else(|_| response_str.to_owned())
}

/// Connect to a remote browser notebook via iroh.
async fn run_connect(endpoint_id_str: &str, uploads: &[std::path::PathBuf], run_file: Option<&std::path::Path>) -> Result<()> {
    use base64::Engine;

    let remote_id: EndpointId = endpoint_id_str
        .parse()
        .context("Invalid endpoint ID")?;

    eprintln!("Connecting to {remote_id}...");

    let endpoint = Endpoint::builder(presets::N0).bind().await?;
    eprintln!("Local endpoint: {}", endpoint.id());

    let connection = endpoint.connect(remote_id, NOTEBOOK_ALPN).await?;
    eprintln!("Connected! Send {{\"id\":1,\"method\":\"help\"}} for available methods.");

    // Upload files if any
    for path in uploads {
        let filename = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let data = tokio::fs::read(path).await.context(format!("Failed to read {}", path.display()))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);

        eprintln!("Uploading {}... ({} bytes)", filename, data.len());

        let req = serde_json::json!({"id": 0, "method": "upload_file", "params": {"filename": filename, "data": b64}});
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(serde_json::to_string(&req)?.as_bytes()).await?;
        send.finish()?;
        let resp = recv.read_to_end(256 * 1024).await?;
        let resp_str = String::from_utf8_lossy(&resp);
        eprintln!("  → {resp_str}");
    }

    // If --run was specified, execute the file and exit
    if let Some(run_path) = run_file {
        eprintln!("Running {}...\n", run_path.display());
        let content = tokio::fs::read_to_string(run_path).await
            .context(format!("Failed to read {}", run_path.display()))?;

        let cells = if content.contains("@app.cell") {
            parse_marimo(&content)
        } else {
            vec![content]
        };

        let stdout = tokio::io::stdout();
        let mut out = stdout;

        for (i, code) in cells.iter().enumerate() {
            let req_json = serde_json::json!({"id": i + 1, "method": "run", "params": {"code": code}});
            let line = serde_json::to_string(&req_json)?;
            let (mut send, mut recv) = connection.open_bi().await?;
            send.write_all(line.as_bytes()).await?;
            send.finish()?;
            let response_data = recv.read_to_end(4 * 1024 * 1024).await?;
            let response_str = String::from_utf8_lossy(&response_data);
            let output = process_response(&response_str, i as u64 + 1).await;
            out.write_all(output.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
        }

        connection.close(0u32.into(), b"done");
        endpoint.close().await;
        return Ok(());
    }

    eprintln!("Reading JSON-RPC from stdin...\n");

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();
    let mut out = stdout;

    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }

        // Parse locally first
        let mut req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = serde_json::json!({"id": null, "error": format!("Parse error: {e}")});
                out.write_all(serde_json::to_string(&resp).unwrap().as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await?;
                continue;
            }
        };

        // Expand code_file → code (read file, replace param)
        if let Some(code_file) = req.params.get("code_file").and_then(|v| v.as_str()).map(|s| s.to_owned()) {
            match tokio::fs::read_to_string(&code_file).await {
                Ok(code) => {
                    req.params["code"] = serde_json::json!(code);
                    req.params.as_object_mut().map(|m| m.remove("code_file"));
                }
                Err(e) => {
                    let resp = serde_json::json!({"id": req.id, "error": format!("Failed to read {code_file}: {e}")});
                    out.write_all(serde_json::to_string(&resp).unwrap().as_bytes()).await?;
                    out.write_all(b"\n").await?;
                    out.flush().await?;
                    continue;
                }
            }
        }

        // Handle help locally — no need to send to browser
        if req.method == "help" {
            let resp = Response { id: req.id, result: Some(build_help_schema()), error: None };
            let json = serde_json::to_string(&resp).unwrap();
            eprintln!("  \x1b[32m✓\x1b[0m help schema returned");
            out.write_all(json.as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
            continue;
        }

        // Re-serialize after possible code_file expansion
        let line = serde_json::to_string(&req).unwrap_or(line);

        // Validate Python syntax locally for code-related methods
        if let Some(code) = extract_code_from_request(&req) {
            if !code.trim().is_empty() {
                if let Err(syntax_err) = validate_python(code) {
                    let resp = Response {
                        id: req.id,
                        result: None,
                        error: Some(structured_error("SYNTAX_ERROR", &format!("Syntax error (caught locally): {syntax_err}"), &req.method, "Fix the Python syntax and try again.")),
                    };
                    out.write_all(serde_json::to_string(&resp).unwrap().as_bytes()).await?;
                    out.write_all(b"\n").await?;
                    out.flush().await?;
                    continue;
                }
            }
        }

        // Send to remote notebook via iroh
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(line.as_bytes()).await?;
        send.finish()?;

        let response_data = recv.read_to_end(4 * 1024 * 1024).await?;
        let response_str = String::from_utf8_lossy(&response_data);
        let output = process_response(&response_str, req.id).await;
        out.write_all(output.as_bytes()).await?;
        out.write_all(b"\n").await?;
        out.flush().await?;
    }

    connection.close(0u32.into(), b"done");
    endpoint.close().await;
    Ok(())
}

/// Extract Python code from a request for local validation.
fn extract_code_from_request(req: &Request) -> Option<&str> {
    match req.method.as_str() {
        "set_cell" | "add_cell" => req.params["code"].as_str(),
        // For run_cell we'd need to know the cell's code, which we don't have in connect mode
        // So we only validate set_cell and add_cell
        _ => None,
    }
}

/// Run in local mode — Monty in-process, no iroh connection.
async fn run_local() -> Result<()> {
    let notebook = Arc::new(Mutex::new(Notebook::new()));

    let endpoint = Endpoint::builder(presets::N0).bind().await?;
    let addr = endpoint.addr();
    eprintln!("Local notebook endpoint: {}", addr.id);
    eprintln!("ALPN: {}", String::from_utf8_lossy(NOTEBOOK_ALPN));
    eprintln!("Listening for connections and stdin JSON-RPC...\n");

    // Spawn iroh connection handler
    let nb_iroh = notebook.clone();
    let ep = endpoint.clone();
    tokio::spawn(async move {
        loop {
            match ep.accept().await {
                Some(incoming) => {
                    let nb = nb_iroh.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_iroh_connection(incoming, nb).await {
                            eprintln!("iroh connection error: {e}");
                        }
                    });
                }
                None => break,
            }
        }
    });

    // Handle stdin JSON-RPC
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();
    let mut out = stdout;

    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                let mut nb = notebook.lock().await;
                let resp = handle_local_request(&mut nb, &req);
                let json = serde_json::to_string(&resp).unwrap();
                out.write_all(json.as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await?;
            }
            Err(e) => {
                let resp = serde_json::json!({"id": null, "error": format!("Parse error: {e}")});
                out.write_all(serde_json::to_string(&resp).unwrap().as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await?;
            }
        }
    }

    endpoint.close().await;
    Ok(())
}

async fn handle_iroh_connection(
    incoming: iroh::endpoint::Incoming,
    notebook: Arc<Mutex<Notebook>>,
) -> Result<()> {
    let connection = incoming.accept()?.await?;
    let alpn = connection.alpn();
    eprintln!(
        "iroh: connection from {} (alpn: {})",
        connection.remote_id(),
        String::from_utf8_lossy(&alpn)
    );

    if alpn != NOTEBOOK_ALPN {
        eprintln!("iroh: wrong ALPN, closing");
        connection.close(1u32.into(), b"wrong alpn");
        return Ok(());
    }

    loop {
        let (mut send, mut recv) = match connection.accept_bi().await {
            Ok(streams) => streams,
            Err(_) => break,
        };

        let data = recv.read_to_end(64 * 1024).await?;
        let text = String::from_utf8_lossy(&data);

        match serde_json::from_str::<Request>(&text) {
            Ok(req) => {
                let mut nb = notebook.lock().await;
                let resp = handle_local_request(&mut nb, &req);
                let json = serde_json::to_string(&resp)?;
                send.write_all(json.as_bytes()).await?;
                send.finish()?;
            }
            Err(e) => {
                let resp = serde_json::json!({"id": null, "error": format!("Parse error: {e}")});
                let json = serde_json::to_string(&resp)?;
                send.write_all(json.as_bytes()).await?;
                send.finish()?;
            }
        }
    }

    Ok(())
}
