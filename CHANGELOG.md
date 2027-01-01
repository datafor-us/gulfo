# Changelog

## [0.5.0](https://github.com/datafor-us/gulfo/compare/v0.4.0...v0.5.0) (2027-01-01)


### Features

* **explorer:** open data on hosts such as GitHub Pages from any site ([75c3626](https://github.com/datafor-us/gulfo/commit/75c3626caf725999838fe92a1f8e4952f7275960))
* give Gulfo Explorer and the QGIS plugin the new Gulfo logo ([1e5c39c](https://github.com/datafor-us/gulfo/commit/1e5c39ccef14c0618ee7102390dae1316f7287dc))


### Bug Fixes

* ask a server for each tile once from a browser ([d5c076d](https://github.com/datafor-us/gulfo/commit/d5c076dd7bcb9c35144764dbe4b34e8efc384c1f))
* **explorer:** start where the active map is, whichever map loads first ([475fbb9](https://github.com/datafor-us/gulfo/commit/475fbb9d772f3e176b25b2ef36c916b02fb1536e))
* join an analysis's inputs to its web address on Windows ([74a0d40](https://github.com/datafor-us/gulfo/commit/74a0d40f1b6ca9053948a6159502c5532a2fab0f))


### Performance Improvements

* ask for what a remote read needs in fewer, larger requests ([57793db](https://github.com/datafor-us/gulfo/commit/57793db790952e3898cef2c527586a68059f0e66))
* **explorer:** convert polygons to the map's CRS once per tile ([26925ba](https://github.com/datafor-us/gulfo/commit/26925ba82d7e1e165b46ae2c6b4413cc1fb82b24))

## [0.4.0](https://github.com/datafor-us/gulfo/compare/v0.3.0...v0.4.0) (2026-12-31)


### Features

* add Gulfo Explorer, a web viewer for any Gulfo data ([5f23192](https://github.com/datafor-us/gulfo/commit/5f2319218690f471827ac86e4b34458475561f92))
* add gulfo-server, serving selections, catalogs and analyses ([6418e98](https://github.com/datafor-us/gulfo/commit/6418e982ed979351536ac609d220a47ada2f5879))
* credit data where it is shown ([d46306e](https://github.com/datafor-us/gulfo/commit/d46306e369ca1181802ed07fcbebe4f7d739785d))
* **explorer:** offer the public samples in the Open dialog ([6f7eb6f](https://github.com/datafor-us/gulfo/commit/6f7eb6fda9af6a0e143d84d4ea540e2fbe119864))
* **qgis:** fill in layers' attribution from the data's credits ([a3ad523](https://github.com/datafor-us/gulfo/commit/a3ad523ec29a93339c9cda506a60bc7ad8a7b23c))
* serve maps, tiles, downloads and standard web services from gulfo-server ([d313256](https://github.com/datafor-us/gulfo/commit/d313256115d6e23174af7c3c1f5f0ec20c681398))
* **server:** take styles from the data or the request, not built-in ramps ([1d5c204](https://github.com/datafor-us/gulfo/commit/1d5c2046bbdcf079401d5d4ba9c189ae99cc0490))


### Bug Fixes

* build for 32-bit targets, WebAssembly among them ([2698150](https://github.com/datafor-us/gulfo/commit/26981501ba971936478036732e1f325e31311f75))
* build without warnings on Windows and with Rust 1.101 ([ccd46a7](https://github.com/datafor-us/gulfo/commit/ccd46a7e56716d44bb66b1536e08b33bd6cb6102))
* bump gulfo-server in Cargo.lock to 0.3.0 and catch stale lockfiles ([ae97bb9](https://github.com/datafor-us/gulfo/commit/ae97bb9933e7721c7b15813a58d6e0364b4f81d5))
* **qgis:** show categories with the same label and color once in legends ([9debefc](https://github.com/datafor-us/gulfo/commit/9debefca3e5f90f379731d15d53ad269536d4ad9))
* **server:** name downloads after all that was asked for ([8136d54](https://github.com/datafor-us/gulfo/commit/8136d54a7fec95945d684c933a3b905f2b0ae773))
* **server:** vector tile styles that QGIS 3.44 can draw ([a954af8](https://github.com/datafor-us/gulfo/commit/a954af868b9682090e54b76aa17cc007095c9370))

## [0.3.0](https://github.com/datafor-us/gulfo/compare/v0.2.0...v0.3.0) (2026-12-24)


### Features

* add gulfo-browse, selection logic for browsing interfaces (display metadata, library facets, choices, default symbology, overview levels) ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* add the Gulfo QGIS plugin ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* analysis outputs inherit their inputs' labels and defaults ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* dimension tools, library templates offered along a dimension of any dataset, named by a template label ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* proxies for HTTP reads, a swappable HTTP transport (the fetch reader option), and dataset listings for browsing ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* spread aggregates, reduce along a dimension, values and after parameters ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* stretch percentiles, parameter titles and descriptions, and categorical array parameters ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))


### Bug Fixes

* bump gulfo-browse in Cargo.lock to 0.2.0 ([e179da2](https://github.com/datafor-us/gulfo/commit/e179da2b7db7894e3081a9a5847c3cdffc60975f))
* library records of collections carry their arrays' attrs ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* open files smaller than the tail read from servers that refuse long suffixes ([b8dba6a](https://github.com/datafor-us/gulfo/commit/b8dba6ab7baf2029326f2edb0c3ec1bbcadde317))
* read and write text files as UTF-8 on every platform ([0429e2b](https://github.com/datafor-us/gulfo/commit/0429e2b6f79d508836252778b1b4fc34bc361da9))

## [0.2.0](https://github.com/datafor-us/gulfo/compare/v0.1.1...v0.2.0) (2026-12-23)


### Features

* analyses in libraries ([3196ec9](https://github.com/datafor-us/gulfo/commit/3196ec9da20067d374d616eec8ef22ed8eaa240c))
* analyses in the C API and Fortran module ([4f75077](https://github.com/datafor-us/gulfo/commit/4f75077703a147188301769a4f87ef86aaa90ef6))
* analysis benchmark and faster evaluation ([d3ac3b5](https://github.com/datafor-us/gulfo/commit/d3ac3b5c6d33c325b54c2ea62f4f7cea8dddcee0))
* analysis conformance cases ([f49bb61](https://github.com/datafor-us/gulfo/commit/f49bb6112898cb05132a01572de92a36f6ed6a4e))
* analysis engine core (calculate, mask, cast, select) ([a766d80](https://github.com/datafor-us/gulfo/commit/a766d808b1441de4deb19b0672302d62c35f8352))
* analysis overviews and materialization ([a949a69](https://github.com/datafor-us/gulfo/commit/a949a6988b5501b239835ead7d8b69b1e69df042))
* analysis projections and block evaluation ([a4904e2](https://github.com/datafor-us/gulfo/commit/a4904e2644ed91ae7054d0d84cfb1d9650fddab8))
* analysis reductions over entries and axes ([d230b08](https://github.com/datafor-us/gulfo/commit/d230b08f1d7e63bf1f0a2e47dc7df8300909c8ef))
* collection index attrs and dataset ids in libraries ([1f5efb2](https://github.com/datafor-us/gulfo/commit/1f5efb231dca6cd300c8d57756d7d533bb21d401))


### Bug Fixes

* build without the analysis feature ([04633a4](https://github.com/datafor-us/gulfo/commit/04633a493ae43cbb86204dcf714eb55e8f5096cb))
* pass ruff and refresh third-party licenses ([c4803cc](https://github.com/datafor-us/gulfo/commit/c4803ccda7ab8135e044a4077670fa59bcbe61c3))
* **py:** use mimalloc v2 to avoid a segfault on new threads ([6f0f46c](https://github.com/datafor-us/gulfo/commit/6f0f46c3034ce412f08ffe7f84cf84e68e637eb6))
* sample nearest overviews like GDAL and keep selected values exact ([3bab5f8](https://github.com/datafor-us/gulfo/commit/3bab5f8947189d05225444c0edb4b810721a2f1e))


### Performance Improvements

* analysis evaluation guided by profiling ([8bebebc](https://github.com/datafor-us/gulfo/commit/8bebebc05271efb1e50b862cb9d36b77150ca9db))
* broadcast zones onto pixels directly, with nearest overviews ([85604bb](https://github.com/datafor-us/gulfo/commit/85604bbcfde187ee8d82e0394a00bee52dabf01d))
* compute broadcasts once per zone, a tile at a time ([4828ff5](https://github.com/datafor-us/gulfo/commit/4828ff59eaef7e889eb52b709c7322b6e4a8908d))
* decode sized zstd frames in one call ([6550b20](https://github.com/datafor-us/gulfo/commit/6550b2073df166786d0d7d52e0a5cc8946e29691))
* evaluate analyses tile by tile ([9dad2d4](https://github.com/datafor-us/gulfo/commit/9dad2d498427f305e87c4a3e2d4f2eb33f96372e))
* evaluate case and in-lists directly ([b29ce78](https://github.com/datafor-us/gulfo/commit/b29ce7878ee6346637e18444b56d8e998e906b6b))

## [0.1.1](https://github.com/datafor-us/gulfo/compare/v0.1.0...v0.1.1) (2026-12-20)


### Bug Fixes

* lock one byte on Windows so writing doesn't block itself ([bb5f743](https://github.com/datafor-us/gulfo/commit/bb5f74307006d252373123415d24f6b9813dbea6))
* **py:** depend on tzdata on Windows for time-zone-aware catalogs ([bfb118a](https://github.com/datafor-us/gulfo/commit/bfb118ae264b2f3a7ff8f841da71bff00cec0708))
* **py:** keep catalog column types in read_stream ([a6749b6](https://github.com/datafor-us/gulfo/commit/a6749b6a697af0fdbddca9f0f0274868b02859d9))

## 0.1.0 (2026-12-20)


### ⚠ BREAKING CHANGES

* make gulfo_reference an independent reader; write with Rust
* **format:** replace per-entry extent with exact coverage
* **stream:** drop the STREAMED flag and mark streams with a zero
* **format:** files written before this change are not readable.

### Features

* add draft spec and prototype ([9d29e1e](https://github.com/datafor-us/gulfo/commit/9d29e1e99923401d48cc10bc73154ee3260ba45d))
* add max_memory budget, read(out=), and tiled irregular overviews ([2e3efd5](https://github.com/datafor-us/gulfo/commit/2e3efd5d0a9ea3ba3f3074550358b00e49501433))
* **codecs:** store -0.0 under decimal's NaN mask ([df2be1a](https://github.com/datafor-us/gulfo/commit/df2be1a27eab6ca231f398163d2e109412b87fbc))
* collection indexes, memory budgets and stream reading in gulfo ([1b1b09f](https://github.com/datafor-us/gulfo/commit/1b1b09ff0e5aa7fe860b39197d6f7905ea54f4af))
* compact full chunks on close and reuse neighbors' pipelines ([6bf9e78](https://github.com/datafor-us/gulfo/commit/6bf9e78089d2e58a0a5918fb29fa7eee2cc655ca))
* **compact:** merge only full chunks in mid-run compactions ([f71a4c0](https://github.com/datafor-us/gulfo/commit/f71a4c0dfee037a5738d6882b4a7159a17969a6b))
* **format:** add crosswalks between grids and projection ([82f52cc](https://github.com/datafor-us/gulfo/commit/82f52cc8ef40bd53b9bda30d0417158958d26b8d))
* **format:** page chunk and slice indexes by entry chunk ([0dd1d4c](https://github.com/datafor-us/gulfo/commit/0dd1d4c11c5e22f2f91bb95748a58bf30d6ea801))
* **format:** reference external grids by fingerprint only; add cell ([42d427c](https://github.com/datafor-us/gulfo/commit/42d427cb0c75498eff45500e0e4d3c6a2132d100))
* **format:** replace per-entry extent with exact coverage ([e113daa](https://github.com/datafor-us/gulfo/commit/e113daa6e42aee6d18a0c2425bf00a446e1e8653))
* **grid:** compute fingerprints with RFC 8785 canonical JSON ([5a4d292](https://github.com/datafor-us/gulfo/commit/5a4d2922df560ac6fa8d2ff8110c0f76ca58d9a3))
* **http:** cap merged range requests and cache chunk ranges ([12a1aee](https://github.com/datafor-us/gulfo/commit/12a1aee769e720766fdc460f85bec80e3297474d))
* I/O stats in Python, reader options for collections, speed ([be7eaef](https://github.com/datafor-us/gulfo/commit/be7eaefa9a677c8cb66f6da36b6f935ffcc952ee))
* **library:** add weft-library.json index of datasets, grids and ([7fbbcbc](https://github.com/datafor-us/gulfo/commit/7fbbcbc4bb4572bed7f307ca46bcfe89db9f8457))
* **overview:** round float mean and sum overviews to the data's ([cc49797](https://github.com/datafor-us/gulfo/commit/cc4979783820449c95ea0ccb3409f3dcdcd89323))
* **py:** expose reader resource limits as gulfo.set_limits ([1727a7f](https://github.com/datafor-us/gulfo/commit/1727a7f57a81b1a15e568557a952df324fcb8523))
* **python:** build irregular grids in gulfo ([bb51b38](https://github.com/datafor-us/gulfo/commit/bb51b38d0087f1306c7fe9b3a3c20cd26972d13e))
* **python:** write crosswalks and add the gulfo command ([b01058a](https://github.com/datafor-us/gulfo/commit/b01058ab5cec4d843a91700f301b6257f9ea0188))
* row groups in tables and a bbox index for irregular grids ([cda263b](https://github.com/datafor-us/gulfo/commit/cda263ba93b2f9f8b186ff2416534ca0e524acb2))
* **rust:** add a reusable grid resolver to the bindings ([8fc8369](https://github.com/datafor-us/gulfo/commit/8fc8369de60a1434538888bc465b19998bd40b1f))
* **rust:** add C ABI and Fortran module ([9f2bdb7](https://github.com/datafor-us/gulfo/commit/9f2bdb7b7bdee7734db9d9ec6bc6a674197bb058))
* **rust:** add Python bindings (weft-rs) and test the Fortran module ([1876b5c](https://github.com/datafor-us/gulfo/commit/1876b5cf0c3fb5a0430ad7d651edcdd2942f60bb))
* **rust:** add Rust reader passing the conformance corpus ([e239240](https://github.com/datafor-us/gulfo/commit/e239240a3cb40909fc52381142307e02eb0cb0a2))
* **rust:** add writer with create, append, overviews and compaction ([336c7ef](https://github.com/datafor-us/gulfo/commit/336c7ef7eab788d2ec955b7bda2d6a8ef2eee6a9))
* **rust:** make the writer byte-identical to the reference ([3732dd6](https://github.com/datafor-us/gulfo/commit/3732dd6d40d80447bac947c229861613f15fb51e))
* **rust:** read crosswalks and build and read libraries ([8720568](https://github.com/datafor-us/gulfo/commit/8720568a0b531427be49e6e54c7beeb1736e773f))
* **rust:** read files over HTTP range requests ([4b4b7a5](https://github.com/datafor-us/gulfo/commit/4b4b7a5d95b7520ed534a07b759f8bb5a516d0fa))
* store partial-chunk writes as slices; parallel encode and decode ([ef74740](https://github.com/datafor-us/gulfo/commit/ef74740af45b28ee360a49e7f0d3cd1c159f86bb))
* **stream:** drop the STREAMED flag and mark streams with a zero ([4239111](https://github.com/datafor-us/gulfo/commit/42391115a6d5c33890a8dbf834ae6cbf68509e1c))
* **writer:** write chunks that reach the axis end whole, padded with ([bdc335a](https://github.com/datafor-us/gulfo/commit/bdc335ad99932acc589e0a27dcd16729a460cd3c))


### Bug Fixes

* **compact:** reclaim dead records right before the rewritten tail ([c8f2707](https://github.com/datafor-us/gulfo/commit/c8f2707a4e1b528c0ce9ee77c010cc1ab91b7a4f))
* **file:** choose default pipelines from the first data after catalog ([469128c](https://github.com/datafor-us/gulfo/commit/469128cd0c4d1195c8cb79271f0a675574403dd8))
* **grid:** drop cells that vanish when clean_coverage re-cleans ([bf034b4](https://github.com/datafor-us/gulfo/commit/bf034b43ac12f299b5e7e287386dbe89d923bff2))
* **grid:** fingerprint grid content instead of encoded BLOB bytes ([fe14f6c](https://github.com/datafor-us/gulfo/commit/fe14f6cf887b807498962b5f9e57fa0a730682a3))
* **overview:** record explicit exact overview means as null decimals ([c2efd13](https://github.com/datafor-us/gulfo/commit/c2efd13daa2c36080716947ebac700ef5a6d1ba6))
* **overview:** store rounded -0 overview results as +0 ([89c51a6](https://github.com/datafor-us/gulfo/commit/89c51a6db87000f209715b1e258701f57f332c91))
* remove blosc codec from spec and code ([855c014](https://github.com/datafor-us/gulfo/commit/855c0149a0135b5f07df3eb1b8c5e406191d52dc))
* remove Parquet and Arrow from spec and code ([2dbe070](https://github.com/datafor-us/gulfo/commit/2dbe0706043932b86185f94a69c0a3cbb22302c8))
* **rust:** create files on the grid of an open file ([ad2a72d](https://github.com/datafor-us/gulfo/commit/ad2a72dd97ec119ce125dc35f65647aaa5b1dceb))
* **writer:** keep -0.0 from disabling the decimal step ([dbb9138](https://github.com/datafor-us/gulfo/commit/dbb9138f0b549bf728c62dd8024d6dd5dbaaeed3))


### Performance Improvements

* **codecs:** faster delta/xor and cheaper ranked selection ([0a0fbac](https://github.com/datafor-us/gulfo/commit/0a0fbac3cf37480de347b2ff8686776a0439664f))
* **container:** copy the compaction journal back by reference ([707f8f6](https://github.com/datafor-us/gulfo/commit/707f8f6ab635b72375adc080d888ff6ed6a2c062))
* faster raster reads and writes ([200a5e2](https://github.com/datafor-us/gulfo/commit/200a5e24a52c74e3c0cb5f412dff3f02b88541de))
* faster small reads and compaction ([d70aa31](https://github.com/datafor-us/gulfo/commit/d70aa310e8d738cb290b1e3dd76197278303299d))
* **grid:** snap topology representative points to the quantum ([7633ef2](https://github.com/datafor-us/gulfo/commit/7633ef20a0344dd244f96b20ecacca4304fc4555))
* halve the cost of year-by-year raster writes ([17e822f](https://github.com/datafor-us/gulfo/commit/17e822f0916abb90a856a001d323895a6ac0bd81))
* rank codec candidates by fast estimates instead of encoding all ([4e3d147](https://github.com/datafor-us/gulfo/commit/4e3d14706f029fc225b11111748800aa595a106b))
* **read:** decode only the requested region of each chunk ([e33fd17](https://github.com/datafor-us/gulfo/commit/e33fd178f5696eeb82af843ab548a333847ac140))
* **rust:** decode and encode chunks on worker threads ([0fd861c](https://github.com/datafor-us/gulfo/commit/0fd861cec090a78c8c78bc50f954bec91a44aac0))
* **rust:** decode only the grid data a read needs ([eb2c1e6](https://github.com/datafor-us/gulfo/commit/eb2c1e67fb342b71c5ff4c13bc7d9c202f541932))
* vectorise read grouping and parallelise irregular overviews ([121c7ca](https://github.com/datafor-us/gulfo/commit/121c7ca5c446e291d8bd4c29652111073f97f8a8))


### Miscellaneous Chores

* release 0.1.0 ([b20c0ea](https://github.com/datafor-us/gulfo/commit/b20c0eab3d3c7302ac1fb5a2a72b9dcb895b14cf))


### Code Refactoring

* make gulfo_reference an independent reader; write with Rust ([26c3013](https://github.com/datafor-us/gulfo/commit/26c30133f8c6fb340f516b7160354c7c07463c06))
