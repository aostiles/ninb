# ninb - Ni Notebook Helper

CLI for controlling [aostiles.com/code](https://aostiles.com/code) notebooks with LLM coding agents.

Communicates with the browser over [iroh](https://github.com/n0-computer/iroh) P2P (QUIC via relay).

## Quick start

```
cargo install --path .
ninb <endpoint-id>
```

Get the endpoint ID by clicking **Connect LLM** in the browser notebook.

Tell your LLM:
```
Use ninb to control notebook <endpoint-id>
```
