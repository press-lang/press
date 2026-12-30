//! Language module tables: map a call spelling to the module path it needs.
//! `steal( lib @ language )` and `steal( @ language )` use these maps to
//! resolve module-qualified bare calls (`math.sqrt`, `fmt.Println`, ...).

/// Library name recorded for `steal( @ language )`: only that language's
/// builtins are included, and no package is installed.
pub const BUILTINS_LIBRARY: &str = "builtins";

/// True when `library` is the builtins-only marker from `steal( @ language )`.
pub fn is_builtins_library(library: &str) -> bool {
    library.eq_ignore_ascii_case(BUILTINS_LIBRARY)
}

/// Canonical language key for matching `@language` calls to a marker.
pub fn canonical_language(language: &str) -> String {
    crate::ecosystem::resolve_language(language)
        .map(|def| def.key.to_ascii_lowercase())
        .unwrap_or_else(|_| language.to_ascii_lowercase())
}

/// Map a call spelling to `(module, member name)` in one language.
pub fn module_for_call_in_language(language: &str, name: &str) -> Option<(String, String)> {
    module_for_canonical_call(&canonical_language(language), name)
}

fn module_for_canonical_call(canonical: &str, name: &str) -> Option<(String, String)> {
    let canonical = match canonical {
        "python-binary" | "python-wheel" => "python",
        other => other,
    };
    if canonical == "go" {
        return go_module_for_call(name);
    }
    if let Some((qualifier, _)) = name.split_once('.') {
        if qualifier.is_empty() {
            return None;
        }
        return Some((module_for_qualifier(canonical, qualifier), name.to_string()));
    }
    let qualifier = bare_qualifier(canonical, name)?;
    Some((
        module_for_qualifier(canonical, qualifier),
        name.to_string(),
    ))
}

fn module_for_qualifier(canonical: &str, qualifier: &str) -> String {
    match canonical {
        "go" => go_module_for_qualifier(qualifier),
        "ruby" => match qualifier {
            "JSON" => "json".to_string(),
            "YAML" => "yaml".to_string(),
            "FileUtils" => "fileutils".to_string(),
            "URI" => "uri".to_string(),
            "Open3" => "open3".to_string(),
            "Base64" => "base64".to_string(),
            "Digest" => "digest".to_string(),
            "Tempfile" => "tempfile".to_string(),
            "Pathname" => "pathname".to_string(),
            "Socket" => "socket".to_string(),
            "Date" => "date".to_string(),
            "Time" => "time".to_string(),
            "Set" => "set".to_string(),
            "CSV" => "csv".to_string(),
            "Logger" => "logger".to_string(),
            "OpenSSL" => "openssl".to_string(),
            "Timeout" => "timeout".to_string(),
            other => other.to_ascii_lowercase(),
        },
        "java" | "kotlin" => match qualifier {
            "Math" => "java.lang".to_string(),
            "System" => "java.lang".to_string(),
            "Arrays" | "Collections" | "List" | "Map" | "Set" => "java.util".to_string(),
            "Files" | "Paths" => "java.nio.file".to_string(),
            other => other.to_string(),
        },
        "c" | "cpp" => match qualifier {
            "pthread" => "pthread".to_string(),
            "std" => "std".to_string(),
            other => other.to_string(),
        },
        _ => qualifier.to_string(),
    }
}

fn bare_qualifier(canonical: &str, name: &str) -> Option<&'static str> {
    match canonical {
        "go" => go_qualifier_for_bare(name),
        "python" => Some(match name {
            "sqrt" | "sin" | "cos" | "tan" | "log" | "log10" | "exp" | "floor" | "ceil"
            | "pow" | "fabs" => "math",
            "system" | "getenv" | "getcwd" | "listdir" | "makedirs" | "remove" | "rename"
            | "getpid" | "environ" => "os",
            "dumps" | "loads" | "load" | "dump" => "json",
            "time" | "sleep" | "strftime" => "time",
            "randint" | "random" | "choice" | "shuffle" | "uniform" => "random",
            "compile" | "match" | "search" | "findall" | "sub" => "re",
            "urlopen" => "urllib.request",
            _ => return None,
        }),
        "javascript" | "typescript" => Some(match name {
            "readFileSync" | "writeFileSync" | "existsSync" | "readdirSync" | "statSync" => "fs",
            "join" | "resolve" | "basename" | "dirname" | "extname" => "path",
            "platform" | "homedir" | "tmpdir" | "cpus" => "os",
            "randomBytes" | "createHash" | "createHmac" => "crypto",
            "execSync" | "spawnSync" | "execFileSync" => "child_process",
            _ => return None,
        }),
        "lua" => Some(match name {
            "format" | "rep" | "sub" | "upper" | "lower" | "split" => "string",
            "insert" | "remove" | "sort" | "concat" => "table",
            "floor" | "ceil" | "sqrt" | "sin" | "cos" | "tan" | "random" => "math",
            "open" | "popen" | "lines" => "io",
            "execute" | "getenv" | "time" | "clock" => "os",
            _ => return None,
        }),
        "ruby" => Some(match name {
            "parse" | "generate" => "json",
            "read" | "write" => "fileutils",
            "now" => "time",
            _ => return None,
        }),
        "php" => Some(match name {
            "strlen" | "strtoupper" | "strtolower" | "substr" | "trim" | "str_replace"
            | "strpos" | "sprintf" | "explode" | "implode" | "str_contains"
            | "str_starts_with" | "str_ends_with" => "strings",
            "max" | "min" | "abs" | "round" | "floor" | "ceil" | "sqrt" | "pow" => "math",
            "json_encode" | "json_decode" => "json",
            "file_get_contents" | "file_put_contents" | "basename" | "dirname" | "realpath" => {
                "filesystem"
            }
            "date" | "strtotime" => "datetime",
            _ => return None,
        }),
        _ => None,
    }
}

/// Map a Go call spelling to `(Go module path, member name)`.
pub fn go_module_for_call(name: &str) -> Option<(String, String)> {
    if let Some((qualifier, _)) = name.split_once('.') {
        if qualifier.is_empty() {
            return None;
        }
        return Some((go_module_for_qualifier(qualifier), name.to_string()));
    }
    let qualifier = go_qualifier_for_bare(name)?;
    Some((go_module_for_qualifier(qualifier), name.to_string()))
}

fn go_module_for_qualifier(qualifier: &str) -> String {
    match qualifier {
        "json" => "encoding/json".to_string(),
        "xml" => "encoding/xml".to_string(),
        "csv" => "encoding/csv".to_string(),
        "hex" => "encoding/hex".to_string(),
        "base64" => "encoding/base64".to_string(),
        "filepath" => "path/filepath".to_string(),
        "http" => "net/http".to_string(),
        "url" => "net/url".to_string(),
        "rand" => "math/rand".to_string(),
        "big" => "math/big".to_string(),
        "bits" => "math/bits".to_string(),
        "cmplx" => "math/cmplx".to_string(),
        "sql" => "database/sql".to_string(),
        "exec" => "os/exec".to_string(),
        "signal" => "os/signal".to_string(),
        "user" => "os/user".to_string(),
        "atomic" => "sync/atomic".to_string(),
        "utf8" => "unicode/utf8".to_string(),
        "template" => "text/template".to_string(),
        "gzip" => "compress/gzip".to_string(),
        "tar" => "archive/tar".to_string(),
        "zip" => "archive/zip".to_string(),
        "sha256" => "crypto/sha256".to_string(),
        "md5" => "crypto/md5".to_string(),
        "hmac" => "crypto/hmac".to_string(),
        "tls" => "crypto/tls".to_string(),
        "x509" => "crypto/x509".to_string(),
        "slog" => "log/slog".to_string(),
        other => other.to_string(),
    }
}

fn go_qualifier_for_bare(name: &str) -> Option<&'static str> {
    Some(match name {
        "Println" | "Printf" | "Print" | "Sprintf" | "Sprint" | "Sprintln" | "Errorf"
        | "Fprintf" | "Fprintln" | "Fprint" | "Scan" | "Scanf" | "Scanln" | "Sscan" => "fmt",
        "ReadFile" | "WriteFile" | "Open" | "OpenFile" | "Create" | "Remove" | "RemoveAll"
        | "Mkdir" | "MkdirAll" | "Rename" | "ReadDir" | "Stat" | "Lstat" | "Getenv"
        | "LookupEnv" | "Setenv" | "Unsetenv" | "Exit" | "Getwd" | "Chdir" | "Getpid"
        | "Executable" | "UserHomeDir" | "Hostname" | "TempDir" | "CreateTemp"
        | "MkdirTemp" | "IsNotExist" | "IsExist" => "os",
        "Split" | "Join" | "Contains" | "ContainsAny" | "ContainsRune" | "HasPrefix"
        | "HasSuffix" | "ToUpper" | "ToLower" | "ToTitle" | "TrimSpace" | "Trim"
        | "TrimLeft" | "TrimRight" | "TrimPrefix" | "TrimSuffix" | "Replace" | "ReplaceAll"
        | "Repeat" | "Fields" | "Index" | "IndexAny" | "LastIndex" | "Count" | "EqualFold"
        | "NewReader" | "SplitN" | "Cut" | "Map" => "strings",
        "Atoi" | "Itoa" | "ParseInt" | "ParseUint" | "ParseFloat" | "ParseBool" | "FormatInt"
        | "FormatUint" | "FormatFloat" | "FormatBool" | "Quote" | "Unquote" => "strconv",
        "Equal" | "NewBuffer" => "bytes",
        "Now" | "Sleep" | "Since" | "Until" | "Unix" | "UnixMilli" | "Date" | "Parse"
        | "ParseDuration" | "After" | "Tick" | "NewTimer" | "NewTicker" => "time",
        "Abs" | "Max" | "Min" | "Sqrt" | "Pow" | "Floor" | "Ceil" | "Round" | "Sin"
        | "Cos" | "Tan" | "Log" | "Log10" | "Exp" | "Mod" | "Hypot" | "Inf" | "NaN"
        | "IsNaN" | "IsInf" => "math",
        "Ints" | "Float64s" | "Strings" | "Slice" | "SliceStable" | "Search"
        | "SearchInts" | "SearchStrings" => "sort",
        "MatchString" | "Match" | "Compile" | "MustCompile" | "QuoteMeta" => "regexp",
        "New" | "Is" | "As" | "Unwrap" => "errors",
        "ReadAll" | "Copy" | "WriteString" => "io",
        "NewWriter" | "NewScanner" => "bufio",
        "Background" | "TODO" | "WithCancel" | "WithTimeout" | "WithDeadline"
        | "WithValue" => "context",
        "Fatal" | "Fatalf" | "Panic" | "Panicf" => "log",
        "Marshal" | "Unmarshal" | "MarshalIndent" | "NewEncoder" | "NewDecoder" | "Valid"
        | "Compact" | "Indent" => "json",
        "Base" | "Dir" | "Ext" | "Clean" | "Rel" | "Walk" | "WalkDir" | "Glob"
        | "FromSlash" | "ToSlash" => "filepath",
        "Command" | "LookPath" => "exec",
        "Get" | "Post" | "Head" | "NewRequest" | "ListenAndServe" | "Serve" | "Handle"
        | "HandleFunc" | "Error" | "NotFound" | "Redirect" => "http",
        "ParseQuery" | "QueryEscape" | "PathEscape" | "JoinPath" => "url",
        _ => return None,
    })
}
