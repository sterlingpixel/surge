# Surge Python Bindings

Zero-dependency `ctypes` wrapper (`surge.py`) over `crates/surge-ffi`
(`libsurge_ffi.so` / `libsurge_ffi.dylib` / `surge_ffi.dll`).

## Build the shared library
```bash
cargo build --release -p surge-ffi
```

## Usage
```python
from surge import Surge

with Surge(name="my-script", port=0, untrusted="accept") as s:
    print("Me:", s.info())
    print("Nearby:", s.peers())

    # Send files or directories (by device name, device-id prefix, or ip:port)
    report = s.send("Living Room TV", ["movie.mkv", "photos/"])
    print(f"Sent {report['files']} file(s) at {report['mbps']:.1f} MB/s")

    # Cast original-quality media with instant Range seeking
    s.cast("Living Room TV", "movie.mkv")
```

Set `SURGE_LIB=/path/to/libsurge_ffi.so` when running outside the repository tree.
