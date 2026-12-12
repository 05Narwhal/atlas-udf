# Test volumes

Packed with `zstd -19`; the tests unpack them in memory.

- `hd102-512`, `hd102-2048`, `hd201-512`, `hd201-2048`: `mkudffs --media-type=hd --blocksize=N --udfrev=R` (udftools 2.3), 8 MiB, filled through the Linux kernel's UDF driver (read-write mount): `hello.txt`, an empty file, `big.bin` (300 000 bytes), `docs/five.bin`, `docs/nämé ü.txt`, a hard link, an empty folder.
- `win250`: a volume made by Windows 11 `format /FS:UDF /R:2.50` (512-byte blocks, metadata partition, embedded metadata bitmap), the partition cut out of a 128 MiB VHD: root files with embedded and long-descriptor content.

`mkudffs` here cannot make 2.50 or 2.60 on any medium that is rewritable, so the metadata partition is covered by the Windows volume only.

Write-once and sparable (X0 measurements, read since X7): `mkudffs --media-type=cdr|dvdr|bdr|cdrw|dvdrw`, 64 MiB. `vat-*` are cut to end at their VAT (`vat-cdr-1.50`: the 1.50 VAT form; `vat-cdr-2.00`, `vat-cdr` 2.01, `vat-dvdr`, `vat-bdr` 2.50, `vat-bdr-2.60`); `cdr` and `dvdr` are whole (the VAT lies below an unrecorded tail). `cdrw` and `dvdrw` hold what the kernel wrote through a read-write mount; `cdrw-empty` and `dvdrw-empty` are fresh `mkudffs` volumes of 32 768 blocks, the sparable volumes the writer runs on (X7).
