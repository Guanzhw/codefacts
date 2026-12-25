use codefacts::{lsp::LspMode, service::CodeFacts};
use std::fs;
use tempfile::{tempdir, TempDir};

fn project(files: &[(&str, &str)]) -> (TempDir, TempDir, CodeFacts) {
    let d = tempdir().unwrap();
    let state = tempdir().unwrap();
    for (file, s) in files {
        let p = d.path().join(file);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    let api = CodeFacts::open_with_lsp(d.path(), state.path().join("idx"), LspMode::Off).unwrap();
    (d, state, api)
}

#[test]
fn prefixes_and_handlers_match_only_explicit_decorators() {
    let(_d,_s,f)=project(&[
        ("pkg/views.py","from flask import Blueprint as B\nview=B('foo',__name__,url_prefix='/blog')\n@view.route('/<int:id>/delete', methods=['POST'])\ndef remove(id): pass\n"),
        ("fake.py","from unrelated import Blueprint\nview=Blueprint('a',__name__,url_prefix='/blog')\n@view.route('/<int:id>/delete',methods=['POST'])\ndef remove(id): pass\n"),
        ("tests/test_view.py","def test_it(client):\n    client.post('/blog/2/delete?q=1')\n    client.get('/blog/2/delete')\n    client.post('/blog/abc/delete')\n    app.post('/blog/2/delete')\n")
    ]);
    let q = "POST /blog/<int:id>/delete";
    let out = f.routes(q, None, None).unwrap();
    assert!(
        out.contains("handler remove at pkg/views.py:4")
            && out.contains("test_view.py:2 test_it")
            && !out.contains("fake.py"),
        "{out}"
    );
    for line in [3, 4, 5] {
        assert!(!out.contains(&format!("test_view.py:{line}")))
    }
    assert!(!f
        .routes(q, Some("pkg"), None)
        .unwrap()
        .contains("test_view.py"));
    assert!(f
        .routes("GET /blog/<int:id>/delete", None, None)
        .unwrap()
        .contains("Declarations shown 0"));
    assert!(f.routes("/foo", None, None).is_err());
}
#[test]
fn composed_router_paths_are_revoked_on_mount_edit_and_competing_module() {
    let (root,_s,f)=project(&[
      ("api/__init__.py",""),
      ("api/views.py","from fastapi import APIRouter as R\nrouter = R(prefix='/users')\n@router.get('/{id}')\nasync def show(id): return id\n"),
      ("api/group.py","from fastapi import APIRouter\nfrom .views import router as resource\nrouter=APIRouter()\nrouter.include_router(resource,prefix='/v1')\n"),
      ("main.py","from fastapi import FastAPI\nfrom api import group\napp=FastAPI()\napp.include_router(group.router,prefix='/public')\n"),
      ("test_main.py","def test_one(client):\n    client.get('/public/v1/users/a')\n")
    ]);
    let query = || {
        f.routes("GET /public/v1/users/{id}", None, Some(2000))
            .unwrap()
    };
    let out = query();
    assert!(
        out.contains("mounted GET")
            && out.contains("handler show")
            && out.contains("api/group.py:4")
            && out.contains("main.py:4")
            && out.len() <= 2000,
        "{out}"
    );
    fs::write(
        root.path().join("api/__init__.py"),
        "group = substitute()\n",
    )
    .unwrap();
    assert!(!query().contains("mounted GET"));
    fs::write(root.path().join("api/__init__.py"), "").unwrap();
    assert!(query().contains("mounted GET"));
    fs::write(root.path().join("api/group.py"), "").unwrap();
    assert!(!query().contains("mounted GET"));
    assert!(f
        .routes("GET /users/{id}", None, None)
        .unwrap()
        .contains("handler show"));
}
#[test]
fn settings_default_is_conditional_and_never_an_implicit_mount() {
    let(_d,_s,f)=project(&[
      ("config.py","class Settings:\n    API_PREFIX: str = '/api'\nsettings = Settings()\n"),
      ("views.py","from fastapi import APIRouter\nrouter=APIRouter()\n@router.post('/x')\ndef x(): pass\n"),
      ("main.py","from fastapi import FastAPI\nfrom views import router\nfrom config import settings\napi=FastAPI()\napi.include_router(router,prefix=settings.API_PREFIX)\n")
    ]);
    let out = f.routes("POST /api/x", None, None).unwrap();
    assert!(
        out.contains("conditional default settings.API_PREFIX=/api at config.py:2")
            && out.contains("main.py:5"),
        "{out}"
    );
}
#[test]
fn factory_local_and_aiohttp_routes_do_not_link_an_unrelated_function() {
    let(_d,_s,f)=project(&[
        ("a.py","from quart import Quart\ndef create_app():\n    app=Quart(__name__)\n    @app.get('/ping')\n    async def pong(): pass\n    return app\n"),
        ("other.py","def pong(): pass\n"),
        ("b.py","from aiohttp import web\nurls=web.RouteTableDef()\n@urls.route('PUT','/ping')\nasync def update(req): pass\n"),
    ]);
    let get = f.routes("GET /ping", None, None).unwrap();
    assert!(
        get.contains("handler pong at a.py:5") && !get.contains("other.py"),
        "{get}"
    );
    let put = f.routes("PUT /ping", None, None).unwrap();
    assert!(
        put.contains("handler update at b.py:4") && !put.contains("pong"),
        "{put}"
    );
}
