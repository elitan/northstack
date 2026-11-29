//! TypeScript generation: api.ts nesting and namespace conflicts.

use northstack::serde::{Deserialize, Serialize};
use northstack::{AuthSession, Ctx, Rpc, RpcResult, TS};

async fn noop(_ctx: Ctx<()>, _input: ()) -> RpcResult<()> {
    Ok(())
}

#[test]
fn generates_nested_api_and_namespaces() {
    let dir = std::env::temp_dir().join(format!(
        "northstack-codegen-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    Rpc::<()>::new()
        .query("billing.invoices.list", noop)
        .mutation("billing.invoices.send", noop)
        .query("me", noop)
        .generate_ts(&dir)
        .unwrap();
    let api = std::fs::read_to_string(dir.join("api.ts")).unwrap();
    assert!(
        api.contains(
            "  billing: {\n    invoices: {\n      list: query(\"billing.invoices.list\"),"
        )
    );
    assert!(api.contains("      send: mutation(\"billing.invoices.send\"),"));
    assert!(api.contains("  me: query(\"me\"),"));
    let procs = std::fs::read_to_string(dir.join("procedures.ts")).unwrap();
    assert!(procs.contains("\"billing.invoices.list\": { kind: \"query\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[should_panic(expected = "also a namespace")]
fn procedure_cannot_also_be_a_namespace() {
    let dir = std::env::temp_dir().join(format!(
        "northstack-codegen-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let _ = Rpc::<()>::new()
        .query("notes", noop)
        .query("notes.list", noop)
        .generate_ts(&dir);
}

#[test]
fn imports_only_what_api_uses() {
    let api_for = |rpc: Rpc<()>| {
        let dir = std::env::temp_dir().join(format!(
            "northstack-codegen-{}",
            northstack::uuid::Uuid::new_v4()
        ));
        rpc.generate_ts(&dir).unwrap();
        let api = std::fs::read_to_string(dir.join("api.ts")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        api
    };
    // No procedures (e.g. after `just remove-example`): no import at all.
    assert!(!api_for(Rpc::new()).contains("import"));
    // Queries only: importing `mutation` would be an unused import.
    let api = api_for(Rpc::new().query("me", noop));
    assert!(api.contains("import { query } from \"./react\";"), "{api}");
}

#[test]
fn removes_stale_files_and_keeps_unchanged_files() {
    let dir = std::env::temp_dir().join(format!(
        "northstack-codegen-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let rpc = Rpc::<()>::new().query("me", noop);
    rpc.generate_ts(&dir).unwrap();
    let stale = dir.join("types/OldType.ts");
    std::fs::write(&stale, "// stale").unwrap();
    let client_path = dir.join("client.ts");
    let before = std::fs::metadata(&client_path).unwrap().modified().unwrap();

    rpc.generate_ts(&dir).unwrap();
    assert!(!stale.exists(), "stale file should be removed");
    assert_eq!(
        std::fs::metadata(&client_path).unwrap().modified().unwrap(),
        before,
        "unchanged file should not be rewritten"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[derive(Serialize, Deserialize, TS)]
enum OrderStatus {
    Pending,
    Paid,
}

#[derive(Serialize, Deserialize, TS)]
struct Order {
    id: i64,
    status: OrderStatus,
}

#[derive(Serialize, Deserialize, TS)]
struct PageMeta {
    total: i64,
}

#[derive(Serialize, Deserialize, TS)]
struct Page<T: TS> {
    items: Vec<T>,
    meta: PageMeta,
}

async fn get_session(_ctx: Ctx<()>, _input: ()) -> RpcResult<Option<AuthSession>> {
    Ok(None)
}

async fn list_orders(_ctx: Ctx<()>, _input: ()) -> RpcResult<Vec<Order>> {
    Ok(vec![])
}

async fn page_orders(_ctx: Ctx<()>, _input: ()) -> RpcResult<Page<Order>> {
    Ok(Page {
        items: vec![],
        meta: PageMeta { total: 0 },
    })
}

#[test]
fn procedures_imports_only_direct_types_not_transitive_dependencies() {
    let dir = std::env::temp_dir().join(format!(
        "northstack-codegen-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    Rpc::<()>::new()
        .query("auth.me", get_session)
        .query("orders.list", list_orders)
        .query("orders.page", page_orders)
        .generate_ts(&dir)
        .unwrap();

    let procs = std::fs::read_to_string(dir.join("procedures.ts")).unwrap();
    // Direct types used in `Procedures` must be imported.
    for used in ["AuthSession", "Order", "Page"] {
        assert!(
            procs.contains(&format!("import type {{ {used} }}")),
            "expected import for {used} in procedures.ts:\n{procs}"
        );
    }
    // Transitive field dependencies must NOT be imported into procedures.ts
    // (they would fail TypeScript's `noUnusedLocals: true`).
    for transitive in ["AuthUser", "AuthOrg", "OrgRole", "OrderStatus", "PageMeta"] {
        assert!(
            !procs.contains(transitive),
            "unexpected transitive import {transitive} in procedures.ts:\n{procs}"
        );
    }

    // All transitive types must still be exported to `types/` and re-exported by `types.ts`.
    let barrel = std::fs::read_to_string(dir.join("types.ts")).unwrap();
    for all in [
        "AuthSession",
        "AuthUser",
        "AuthOrg",
        "OrgRole",
        "Order",
        "OrderStatus",
        "Page",
        "PageMeta",
    ] {
        assert!(
            dir.join(format!("types/{all}.ts")).is_file(),
            "missing types/{all}.ts"
        );
        assert!(
            barrel.contains(&format!("export type {{ {all} }}")),
            "missing {all} in types.ts:\n{barrel}"
        );
    }

    std::fs::remove_dir_all(dir).unwrap();
}
