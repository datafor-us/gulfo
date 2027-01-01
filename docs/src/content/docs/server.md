---
title: Run a server
description: When a Gulfo server helps, and how to start one.
---

You don't need a server to share Gulfo files. One helps when:

- people have **slow connections**. The server sends just the values they ask for, not whole blocks;
- **calculations read a lot of data**. The server does the work next to the data and sends the result;
- people use **other software**. The server offers standard map services (WMS and tiles) and downloads in common formats.

## Start one

For now, you build it from the source, which needs [Rust](https://rustup.rs):

```sh
git clone https://github.com/datafor-us/gulfo
cd gulfo
cargo run --release -p gulfo-server -- serve /path/to/my-study
```

It listens at `http://127.0.0.1:8080/`, which only your own computer can reach. Python and QGIS use that address like any other. They notice that it's a server and ask it for less.

:::note
The server can include the Explorer, so that opening its address shows your data on a map. [The server's documentation](/gulfo/reference/server/running-a-server/) says how to build it that way.
:::

:::caution
The server doesn't ask for passwords. To limit who can use it, put it behind a web server that does, such as nginx or Caddy.
:::

All the options are in the [server's documentation](/gulfo/reference/server/running-a-server/).
