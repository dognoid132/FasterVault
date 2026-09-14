# FasterVault
This project enables faster search and querying of your Obsidian knowledge vault for both users and agents. It is primarily written in Rust and Python.

###
The project composes of two parts of work:

First, a Rust-based CLI and local vault service that provides direct access to the Obsidian vault. It is responsible for reading and parsing Markdown files, watching file changes, managing metadata, performing incremental indexing, and providing fast lexical search. It also exposes local APIs for the Python middleware and MCP interface.

Second, a Python-based middleware responsible for generating embeddings, performing vector and hybrid retrieval, orchestrating RAG workflows with LangChain and LangGraph, constructing prompt context, interacting with LLMs, and managing agent workflows. Also we should provide a MCP interface acts as a thin adapter that exposes these capabilities to AI agents.
