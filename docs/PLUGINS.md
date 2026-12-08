# Writing OpenAIO Plugins

OpenAIO supports external Windows DLL plugins (`*.dll`) placed in either:

- `<exe directory>\plugins\`
- `%APPDATA%\OpenAIO\plugins\`

> **Security Warning:** Plugins execute **in-process** inside `open-aio.exe` and `open-aio-cli.exe`. Only install plugin DLLs from sources you trust.

## ABI Overview (`OAIO_PLUGIN_ABI_VERSION = 1`)

Every plugin DLL must export one C symbol:

```c
const OaioPluginVTable* oaio_plugin_entry(void);
```

Where `OaioPluginVTable` has the following layout:

```c
#include <stdint.h>

#define OAIO_PLUGIN_ABI_VERSION 1

typedef struct OaioPluginVTable {
    uint32_t abi_version;
    const char* (*name)(void);
    char* (*enumerate)(void);
    char* (*controls)(const char* dev_id);
    char* (*get)(const char* dev_id, const char* ctrl_id);
    char* (*set)(const char* dev_id, const char* ctrl_id, const char* value_json);
    void (*free_string)(char* ptr);
} OaioPluginVTable;
```

### String Ownership and JSON Schemas

- `name()` returns a static NUL-terminated UTF-8 string (never passed to `free_string`).
- `enumerate()`, `controls()`, `get()`, and `set()` return heap-allocated NUL-terminated UTF-8 JSON strings that the host frees using `free_string(ptr)`.
- `enumerate()` returns a JSON array of `DeviceInfo`:
  ```json
  [
    {
      "id": "plugin:my-dev:1",
      "name": "My Peripheral",
      "vendor": "Acme",
      "category": "Other",
      "vid": null,
      "pid": null,
      "firmware": "v1.0",
      "driver": "my-plugin"
    }
  ]
  ```
- `controls(dev_id)` returns a JSON array of `Control` objects (`Toggle`, `Slider`, `Choice`, `ReadOnly`, `Meter`, `Action`, `Color`, `KeyGrid`, `Eq`).
- `get(dev_id, ctrl_id)` and `set(dev_id, ctrl_id, value_json)` return a JSON envelope:
  - Success: `{"ok": <Value>}` (for `set`, `{"ok": null}` is accepted)
  - Failure: `{"err": "error message"}`

## Writing a Plugin in Rust

1. Create a `cdylib` crate depending on `oaio-plugin-api`.
2. Implement `Default` and `oaio_plugin_api::Plugin` for your struct.
3. Call `oaio_plugin_api::export_plugin!(YourPlugin);`.

See `plugins/example-plugin/src/lib.rs` for a complete working example. The `export_plugin!` macro wraps all FFI calls in `std::panic::catch_unwind` and serializes plugin state behind a `Mutex`.

## Writing a Plugin in C

Implement the seven vtable callbacks, allocate JSON strings with `malloc`/`strdup` (or a matching `free_string` implementation that calls `free(ptr)`), and export `oaio_plugin_entry`:

```c
#include <stdlib.h>
#include <string.h>

static char* dup_str(const char* s) {
    size_t len = strlen(s) + 1;
    char* out = (char*)malloc(len);
    if (out) memcpy(out, s, len);
    return out;
}

static const char* plugin_name(void) { return "C Sample Plugin"; }
static char* plugin_enumerate(void) {
    return dup_str("[{\"id\":\"c:demo\",\"name\":\"C Demo\",\"vendor\":\"Example\",\"category\":\"Other\",\"vid\":null,\"pid\":null,\"firmware\":null,\"driver\":\"c-demo\"}]");
}
static char* plugin_controls(const char* dev) {
    (void)dev;
    return dup_str("[{\"id\":\"flag\",\"label\":\"Enable\",\"group\":\"General\",\"kind\":\"Toggle\",\"writable\":true}]");
}
static char* plugin_get(const char* dev, const char* ctrl) {
    (void)dev; (void)ctrl;
    return dup_str("{\"ok\":{\"Bool\":true}}");
}
static char* plugin_set(const char* dev, const char* ctrl, const char* val) {
    (void)dev; (void)ctrl; (void)val;
    return dup_str("{\"ok\":null}");
}
static void plugin_free_string(char* p) { free(p); }

static const OaioPluginVTable VTABLE = {
    OAIO_PLUGIN_ABI_VERSION,
    plugin_name,
    plugin_enumerate,
    plugin_controls,
    plugin_get,
    plugin_set,
    plugin_free_string
};

__declspec(dllexport) const OaioPluginVTable* oaio_plugin_entry(void) {
    return &VTABLE;
}
```
