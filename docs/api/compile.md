# 模块 `compile`

模块字节码编译器标准库（对标 Erlang `compile` 模块）。
支持在当前 VM 进程内将单个或一批关联 `.cer` 源文件/内存源码编译为 `CCM2` (`.ccm`) 预编译字节码产物，
既可通过 `OptionItem::Binary` 在纯内存中生成字节码并配合 `code:load_binary/3` / `code:atomic_load/1` 实现零落盘原子热更新，
也可通过 `OptionItem::Outdir(dir)` 在整批编译校验通过后统一落盘写出 `<dir>/<module>.ccm`。

## 导出类型

### `enum OptionItem`

```cer
enum OptionItem {
    Binary,
    Outdir(String),
    IncludeDir(String),
    DebugInfo,
    StripDebug,
    EmbedSource,
    KeepPrivateNames,
    Deterministic
}
```

编译选项（对标 Erlang `compile:option()`）。

### `struct Artifact`

```cer
struct Artifact { module_name: String, ccm_bytes: Binary, output_path: String }
```

单模块编译结果产物。

## 导出函数

### `compile:file/1`

```cer
file(path: String): Result<Artifact, String>
```

读取 `.cer` 文件（可省略 `.cer` 后缀）并在进程内编译为同目录下的 `<module>.ccm` 字节码文件。

### `compile:file/2`

```cer
file(path: String, opts: Vec<OptionItem>): Result<Artifact, String>
```

按给定编译选项编译 `.cer` 文件（支持 `OptionItem::Binary` 纯内存字节码返回或 `OptionItem::Outdir(dir)` 指定输出目录）。

### `compile:file_binary/1`

```cer
file_binary(path: String): Result<{String, Binary}, String>
```

读取 `.cer` 文件并仅在内存中编译为 `{module_name, ccm_bytes}`，不触发任何磁盘写入。

### `compile:files/2`

```cer
files(paths: Vec<String>, opts: Vec<OptionItem>): Result<Vec<Artifact>, String>
```

按拓扑顺序依次在进程内批量编译多个 `.cer` 文件（共享同一套编译选项）。
前序模块新产出的宏与函数签名自动在内存临时叠加层中对后续模块可见，不污染运行态 VM；
任一模块编译失败则整批中止且不写出任何半成品 `.ccm` 文件。

### `compile:files_batch/1`

```cer
files_batch(entries: Vec<{String, Vec<OptionItem>}>): Result<Vec<Artifact>, String>
```

按拓扑顺序依次在进程内批量编译多个 `{path, opts}` 条目（支持每个模块指定独立的 `Outdir` 与 `IncludeDir`）。
全部模块编译校验通过后才统一落盘（非 `Binary` 项），完美配合 `code:atomic_load/1`。

### `compile:source/2`

```cer
source(module_hint: String, src: String): Result<Artifact, String>
```

将内存中的 `.cer` 源码编译为 `CCM2` 字节码产物（默认不落盘；若 `module_hint` 非空则同时校验 `module` 头一致）。

### `compile:source/3`

```cer
source(module_hint: String, src: String, opts: Vec<OptionItem>): Result<Artifact, String>
```

按给定编译选项编译内存中的 `.cer` 源码；仅当显式传入 `OptionItem::Outdir(dir)` 且未设置 `OptionItem::Binary` 时落盘写出 `.ccm`。

### `compile:forms/2`

```cer
forms(module_hint: String, src: String): Result<Artifact, String>
```

对标 Erlang `compile:forms/1,2`：在内存中编译动态生成的 `.cer` 模块源码并返回 `Artifact`（纯内存，无磁盘写入）。

### `compile:forms/3`

```cer
forms(module_hint: String, src: String, opts: Vec<OptionItem>): Result<Artifact, String>
```

对标 Erlang `compile:forms/2`：按给定选项编译动态生成的 `.cer` 模块源码。
