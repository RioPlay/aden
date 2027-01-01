// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use serde_json::Value;
use std::process::Command;

#[test]
fn c_declarators_preserve_functions_without_inventing_callback_targets() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("main.c"),
        "#define __initdata\n\
         void (*__initdata late_time_init)(void);\n\
         int initialized = 1;\n\
         int (*get_callback(void))(int);\n\
         void real_function(void) {}\n\
         void start_kernel(void) { real_function(); if (late_time_init) late_time_init(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("foreign.c"),
        "static void late_time_init(void) {}\n",
    )
    .unwrap();
    let invoke = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_aden"))
            .args(args)
            .current_dir(root.path())
            .env("ADEN_DATA_DIR", data.path())
            .env_remove("ADEN_STORE")
            .env_remove("ADEN_PROJECT")
            .env_remove("ADEN_SKIP_AUTO_GEN")
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
        result.stdout
    };
    invoke(&["gen", ".", "--quiet"]);
    let initialized: Value =
        serde_json::from_slice(&invoke(&["locate", "--symbol", "initialized"])).unwrap();
    assert_eq!(
        initialized["resolution"]["state"], "not_found",
        "{initialized}"
    );
    let callback: Value =
        serde_json::from_slice(&invoke(&["locate", "--symbol", "late_time_init"])).unwrap();
    assert_eq!(callback["resolution"]["state"], "unique", "{callback}");
    assert!(
        callback["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| { item["file"] != "main.c" }),
        "the pointer declaration must not become a function: {callback}"
    );
    for name in ["real_function", "get_callback", "start_kernel"] {
        let value: Value = serde_json::from_slice(&invoke(&["locate", "--symbol", name])).unwrap();
        assert_eq!(value["resolution"]["state"], "unique", "{value}");
    }
    let value: Value = serde_json::from_slice(&invoke(&[
        "query",
        "--impact",
        "start_kernel",
        "--depth",
        "1",
    ]))
    .unwrap();
    let anchors: Vec<_> = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["anchor"].as_str())
        .collect();
    assert!(
        anchors
            .iter()
            .any(|anchor| anchor.ends_with("#real_function"))
    );
    assert!(
        anchors
            .iter()
            .all(|anchor| !anchor.ends_with("#late_time_init")),
        "unexpected direct callback edge: {value}"
    );
    invoke(&["gen", ".", "--quiet"]);
    let warm: Value = serde_json::from_slice(&invoke(&[
        "query",
        "--impact",
        "start_kernel",
        "--depth",
        "1",
    ]))
    .unwrap();
    assert_eq!(value["items"], warm["items"]);
}

#[test]
fn c_callers_follow_visible_external_declarations_to_the_unique_body() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let write = |file, source| {
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    };
    write(
        "inline.c",
        "extern int target(int x);\nint inline_caller(int x) { return target(x); }\n",
    );
    write(
        "api.h",
        "#ifndef API_H\n#define API_H\nint target(int x);\n#endif\n",
    );
    write(
        "app/header.c",
        "#include \"../api.h\"\nint header_caller(int x) { return target(x); }\n",
    );
    write(
        "lib/impl.c",
        "#include \"../api.h\"\nint target(int x) { return x; }\nextern int target(int x);\n",
    );
    write(
        "static.c",
        "static int target(int x);\nextern int target(int x);\nint target(int x) { return x; }\nint static_caller(int x) { return target(x); }\n",
    );
    write(
        "foreign.c",
        "#if FEATURE\n#include \"api.h\"\n#endif\nint maybe_caller(int x) { return target(x); }\n",
    );
    write(
        "callback.c",
        "#include \"api.h\"\nint callback_caller(int (*target)(int)) { return target(0); }\n",
    );
    write("api_only.h", "int external_api(int x);\n");
    write("other_api.h", "int external_api(int x);\n");
    write(
        "inc/helper.h",
        "static inline int helper(int x) { return x; }\n",
    );
    write(
        "lib/optional.c",
        "#ifdef FEATURE\nint optional_fn(int x) { return x; }\n#endif\n",
    );
    write(
        "lib/cpp.cpp",
        "extern \"C\" int cpp_api(int x) { return x; }\n",
    );
    write(
        "lib/hidden.c",
        "static int hidden_fn(int x) { return x; }\n",
    );
    write(
        "app/compat.c",
        "#include \"../api_only.h\"\n#include \"helper.h\"\n\
         int external_caller(int x) { return external_api(x); }\n\
         int helper_caller(int x) { return helper(x); }\n\
         int optional_caller(int x) { return optional_fn(x); }\n\
         int cpp_caller(int x) { return cpp_api(x); }\n\
         int hidden_caller(int x) { return hidden_fn(x); }\n",
    );
    write(
        "variants.c",
        "void platform_a(void) {}\nvoid platform_b(void) {}\n\
         #ifdef FEATURE\nvoid platform_dispatch(void) { platform_a(); }\n\
         #else\nvoid platform_dispatch(void) { platform_b(); }\n#endif\n",
    );

    let invoke = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_aden"))
            .args(args)
            .current_dir(root.path())
            .env("ADEN_DATA_DIR", data.path())
            .env_remove("ADEN_STORE")
            .env_remove("ADEN_PROJECT")
            .env_remove("ADEN_SKIP_AUTO_GEN")
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
        result.stdout
    };
    let incoming = |anchor: &str| {
        let result: Value = serde_json::from_slice(&invoke(&[
            "query",
            "--backlinks",
            anchor,
            "--edge-type",
            "Calls",
            "--depth",
            "1",
        ]))
        .unwrap();
        let mut callers: Vec<String> = result["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["anchor"].as_str())
            .filter(|item| *item != anchor)
            .map(|item| item.rsplit_once('#').unwrap().1.to_owned())
            .collect();
        callers.sort();
        callers
    };

    invoke(&["gen", ".", "--quiet"]);
    let located: Value =
        serde_json::from_slice(&invoke(&["locate", "--symbol", "target"])).unwrap();
    let items = located["items"].as_array().unwrap();
    let anchor_for = |file: &str| {
        items.iter().find(|item| item["file"] == file).unwrap()["anchor"]
            .as_str()
            .unwrap()
    };
    let implementation = anchor_for("lib/impl.c");
    let local = anchor_for("static.c");
    let prototype = anchor_for("inline.c");
    let check_variant_edges = || {
        for symbol in ["platform_a", "platform_b"] {
            let located: Value =
                serde_json::from_slice(&invoke(&["locate", "--symbol", symbol])).unwrap();
            let anchor = located["items"][0]["anchor"].as_str().unwrap();
            assert_eq!(incoming(anchor), ["platform_dispatch"], "{symbol}");
        }
    };
    check_variant_edges();
    assert_eq!(incoming(implementation), ["header_caller", "inline_caller"]);
    assert_eq!(incoming(local), ["static_caller"]);
    assert!(incoming(prototype).is_empty());
    let definition: Value =
        serde_json::from_slice(&invoke(&["understand", implementation])).unwrap();
    assert!(
        definition
            .to_string()
            .contains("int target(int x) { return x; }"),
        "{definition}"
    );
    for (symbol, file, expected) in [
        ("external_api", "api_only.h", Some("external_caller")),
        ("external_api", "other_api.h", None),
        ("helper", "inc/helper.h", Some("helper_caller")),
        ("optional_fn", "lib/optional.c", Some("optional_caller")),
        ("cpp_api", "lib/cpp.cpp", Some("cpp_caller")),
        ("hidden_fn", "lib/hidden.c", None),
    ] {
        let located: Value =
            serde_json::from_slice(&invoke(&["locate", "--symbol", symbol])).unwrap();
        let candidate = located["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["file"] == file)
            .unwrap();
        assert_eq!(
            incoming(candidate["anchor"].as_str().unwrap()),
            expected.into_iter().collect::<Vec<_>>(),
            "{file} {symbol}"
        );
    }

    write(
        "second.c",
        "#if FEATURE\nint target(int x) { return x + 1; }\n#endif\n",
    );
    invoke(&["gen", ".", "--quiet"]);
    assert!(incoming(implementation).is_empty());
    assert_eq!(incoming(local), ["static_caller"]);
    assert_eq!(incoming(prototype), ["inline_caller"]);
    check_variant_edges();

    write("second.c", "int target(int x) { return x + 1; }\n");
    invoke(&["gen", ".", "--quiet"]);
    assert!(incoming(implementation).is_empty());

    write("second.c", "int other(int x) { return x + 1; }\n");
    invoke(&["gen", ".", "--quiet"]);
    assert_eq!(incoming(implementation), ["header_caller", "inline_caller"]);
    assert!(incoming(prototype).is_empty());
}
