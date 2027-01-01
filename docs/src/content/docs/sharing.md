---
title: Share data online
description: Put Gulfo files on a web host, so that anyone can open them without downloading them whole.
---

A Gulfo file can be read straight from a web host. You don't need a map server or a database.

## 1. Describe what you have

Put your files in a folder and write a **library**, a small index of what's in it:

```python
gulfo.write_library("my-study/", title="My flood study")
```

This adds `gulfo-library.json` to the folder. Write it again whenever the files change.

## 2. Upload the folder

Any host will do if it can send part of a file (a *range request*). Amazon S3, Cloudflare R2, Google Cloud Storage and most web servers can.

To open the data in the Explorer from another site, the host must also allow requests from other sites (*CORS*). Allow `GET` and `HEAD`, and the `Range` header. In S3, that is:

```json
[
  {
    "AllowedOrigins": ["*"],
    "AllowedMethods": ["GET", "HEAD"],
    "AllowedHeaders": ["Range"],
    "ExposeHeaders": ["Content-Range", "Content-Length", "ETag"]
  }
]
```

:::tip
GitHub Pages works too, with nothing to set up.
:::

## 3. Send people the link

**In the Explorer**, put the address of your folder after `#url=`:

```text
https://datafor-us.github.io/gulfo/explorer/#url=https://data.example.org/my-study/
```

**In Python:**

```python
library = gulfo.open_library("https://data.example.org/my-study/")
print([d["id"] for d in library.datasets])

data = library.dataset("flood")
data["depth"].read(scenario="high", year=2050)
```

**In QGIS**, [open the same address](/gulfo/qgis/) with the plugin.

:::caution
Don't change or compact a file while people are reading it. Upload the new version under a new name, and then write the library again.
:::
