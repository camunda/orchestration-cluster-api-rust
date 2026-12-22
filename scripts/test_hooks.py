#!/usr/bin/env python3
"""Unit tests for the post-processing hooks under `scripts/hooks/`.

Run with:

    make test-docs
    python3 -m unittest discover -s scripts -t . -p 'test_*.py'

Scope: the text transforms the hooks apply, plus a guard on the stdlib surface
the hooks are allowed to use. The `bundle` CI job runs the hooks for real
against freshly generated output, but that only proves they do not crash on
whatever interpreter the runner happens to ship -- it cannot see a transform
that has silently stopped firing, and it cannot see a too-new stdlib call
sitting on a code path that run did not take. Those are the regressions
guarded here, and each guard targets the *class* of defect rather than the
single instance that prompted it.
"""

from __future__ import annotations

import ast
import json
import re
import tempfile
import unittest
from pathlib import Path

from scripts.hooks import hook_02_semantic_field_types
from scripts.hooks import hook_07_sdk_facade
from scripts.hooks import hook_08_version_skew_tolerance
from scripts.hooks import hook_11_optional_body_json
from scripts.hooks import hook_12_strip_variant_discriminators
from scripts.hooks import hook_13_present_when
from scripts.hooks import hook_14_error_status_dispatch
from scripts.hooks import hook_15_rfc3339_datetime_query
from scripts.hooks import hook_16_operation_servers
from scripts.hooks import hook_17_scalar_allof_wrappers
from scripts.hooks import hook_19_clearable_date_time
from scripts.hooks import hook_20_client_default_tls
from scripts.hooks import hook_21_multi_value_discriminators
from scripts.hooks import hook_22_defaulted_discriminators
from scripts.hooks.common import Context, snake_case

_REPO_ROOT = Path(__file__).resolve().parents[1]
_SCRIPTS_DIR = _REPO_ROOT / "scripts"


class ClientDefaultTlsTest(unittest.TestCase):
    GENERATED = (
        '[dependencies]\nreqwest = { version = "^0.13" }\n\n'
        '[features]\ndefault = ["native-tls"]\n'
        'native-tls = ["reqwest/native-tls"]\nrustls = ["reqwest/rustls"]\n'
    )

    def test_rustls_becomes_default_with_post_quantum_preferred(self):
        out = hook_20_client_default_tls.transform(self.GENERATED)
        self.assertIn('default = ["rustls"]', out)
        self.assertIn('native-tls = ["reqwest/native-tls"]', out)
        self.assertIn(hook_20_client_default_tls.RUSTLS_FEATURE, out)
        self.assertIn('"prefer-post-quantum"', out)

    def test_idempotent(self):
        once = hook_20_client_default_tls.transform(self.GENERATED)
        self.assertEqual(once, hook_20_client_default_tls.transform(once))

    def test_unexpected_shape_fails(self):
        with self.assertRaises(SystemExit):
            hook_20_client_default_tls.transform('[dependencies]\n[features]\ndefault = []\n')


class GuardOptionalJsonBodyTest(unittest.TestCase):
    """`hook_11` wraps `req_builder.json(&params.x)` when `x` is an `Option`."""

    def _run_hook(self, files: dict[str, str]) -> tuple[Path, Context]:
        tmp = Path(tempfile.mkdtemp())
        apis = tmp / "src" / "apis"
        apis.mkdir(parents=True)
        for name, body in files.items():
            # Bytes, so the fixture's line endings survive regardless of platform.
            (apis / name).write_bytes(body.encode("utf-8"))
        ctx = Context(client_dir=tmp, spec={}, schemas={})
        hook_11_optional_body_json.run(ctx)
        return apis, ctx

    def test_guards_an_optional_body(self):
        apis, _ = self._run_hook(
            {
                "secret_api.rs": (
                    "pub struct ListSecretsParams {\n"
                    "    pub filter: Option<SecretFilter>,\n"
                    "}\n"
                    "    req_builder = req_builder.json(&params.filter);\n"
                )
            }
        )
        out = (apis / "secret_api.rs").read_text(encoding="utf-8")
        self.assertIn("if let Some(ref body) = params.filter {", out)
        self.assertIn("req_builder = req_builder.json(body);", out)
        self.assertNotIn("req_builder.json(&params.filter)", out)

    def test_leaves_a_required_body_unconditional(self):
        apis, _ = self._run_hook(
            {
                "deployment_api.rs": (
                    "pub struct CreateDeploymentParams {\n"
                    "    pub body: DeploymentRequest,\n"
                    "}\n"
                    "    req_builder = req_builder.json(&params.body);\n"
                )
            }
        )
        out = (apis / "deployment_api.rs").read_text(encoding="utf-8")
        self.assertIn("req_builder = req_builder.json(&params.body);", out)
        self.assertNotIn("if let Some(", out)

    def test_is_idempotent(self):
        source = (
            "pub struct ListSecretsParams {\n"
            "    pub filter: Option<SecretFilter>,\n"
            "}\n"
            "    req_builder = req_builder.json(&params.filter);\n"
        )
        apis, ctx = self._run_hook({"secret_api.rs": source})
        once = (apis / "secret_api.rs").read_bytes()
        hook_11_optional_body_json.run(ctx)
        self.assertEqual((apis / "secret_api.rs").read_bytes(), once)

    def test_preserves_lf_line_endings(self):
        """The generated tree is LF-only; rewriting must not translate newlines.

        Without explicit newline handling this passes on Linux and silently
        rewrites every line to CRLF on Windows.
        """
        apis, _ = self._run_hook(
            {
                "secret_api.rs": (
                    "pub struct ListSecretsParams {\n"
                    "    pub filter: Option<SecretFilter>,\n"
                    "}\n"
                    "    req_builder = req_builder.json(&params.filter);\n"
                )
            }
        )
        self.assertNotIn(b"\r\n", (apis / "secret_api.rs").read_bytes())


_MODELS_DIR = _REPO_ROOT / "client" / "src" / "models"

_TAG_RE = hook_12_strip_variant_discriminators._TAG_RE
_VARIANT_RE = hook_12_strip_variant_discriminators._VARIANT_RE


def _make_models(files: dict[str, str]) -> tuple[Path, Context]:
    tmp = Path(tempfile.mkdtemp())
    models = tmp / "src" / "models"
    models.mkdir(parents=True)
    for name, body in files.items():
        (models / name).write_bytes(body.encode("utf-8"))
    ctx = Context(client_dir=tmp, spec={}, schemas={})
    return models, ctx


_ENUM_FIXTURE = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]\n"
    '#[serde(tag = "contentType")]\n'
    "pub enum Content {\n"
    '    #[serde(rename = "TEXT")]\n'
    "    Text(Box<models::TextContent>),\n"
    '    #[serde(rename = "OBJECT")]\n'
    "    Object(Box<models::ObjectContent>),\n"
    "}\n"
)

# A required discriminator threaded through `new()` (both a param and an initializer).
_TEXT_VARIANT = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
    "pub struct TextContent {\n"
    "    /// The content type discriminator.\n"
    '    #[serde(rename = "contentType")]\n'
    "    pub content_type: String,\n"
    "    /// The text content.\n"
    '    #[serde(rename = "text")]\n'
    "    pub text: String,\n"
    "}\n\n"
    "impl TextContent {\n"
    "    pub fn new(content_type: String, text: String) -> TextContent {\n"
    "        TextContent { content_type, text }\n"
    "    }\n"
    "}\n"
)

# A discriminator that is the struct's only field — stripping empties the struct.
_OBJECT_VARIANT = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
    "pub struct ObjectContent {\n"
    "    /// The content type discriminator.\n"
    '    #[serde(rename = "contentType")]\n'
    "    pub content_type: String,\n"
    "}\n\n"
    "impl ObjectContent {\n"
    "    pub fn new(content_type: String) -> ObjectContent {\n"
    "        ObjectContent {\n"
    "            content_type,\n"
    "        }\n"
    "    }\n"
    "}\n"
)


# An enum tagged on a Rust keyword (`type`), whose variant struct was *already*
# stripped of the discriminator in a prior generation — only the markdown doc remains
# stale. Exercises the doc-cleanup branch independently of struct stripping (so a
# regression that skips it when the struct is already clean is caught), and the
# raw-identifier (`r#type`) mapping the generator applies to keyword field names.
_KEYWORD_ENUM = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]\n"
    '#[serde(tag = "type")]\n'
    "pub enum JobResult {\n"
    '    #[serde(rename = "userTask")]\n'
    "    UserTask(Box<models::JobResultUserTask>),\n"
    "}\n"
)

# The variant struct as it stands *after* a prior generation stripped the tag: it no
# longer declares the discriminator field, so `_strip_discriminator` is a no-op on it.
_STRIPPED_VARIANT = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
    "pub struct JobResultUserTask {\n"
    "    /// Whether the task was denied.\n"
    '    #[serde(rename = "denied")]\n'
    "    pub denied: bool,\n"
    "}\n\n"
    "impl JobResultUserTask {\n"
    "    pub fn new(denied: bool) -> JobResultUserTask {\n"
    "        JobResultUserTask { denied }\n"
    "    }\n"
    "}\n"
)


# A discriminator the generator rendered as a *multiline* `#[serde(...)]` attribute —
# exactly how it formats any field carrying more than one directive (here an optional
# discriminator with `skip_serializing_if`). A line-local `#[serde(rename = ...)]` match
# misses this shape entirely, leaving the tag re-declared and the variant un-decodable.
_MULTILINE_VARIANT = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
    "pub struct ObjectContent {\n"
    "    /// The content type discriminator.\n"
    "    #[serde(\n"
    '        rename = "contentType",\n'
    '        skip_serializing_if = "Option::is_none"\n'
    "    )]\n"
    "    pub content_type: Option<String>,\n"
    "    /// The object payload.\n"
    '    #[serde(rename = "object")]\n'
    "    pub object: Option<serde_json::Value>,\n"
    "}\n\n"
    "impl ObjectContent {\n"
    "    pub fn new(object: Option<serde_json::Value>) -> ObjectContent {\n"
    "        ObjectContent {\n"
    "            content_type: None,\n"
    "            object,\n"
    "        }\n"
    "    }\n"
    "}\n"
)


class StripVariantDiscriminatorsTest(unittest.TestCase):
    """`hook_12` removes the re-declared discriminator field from every variant struct
    of a `#[serde(tag = ...)]` enum, along with its `new()` param and initializer."""

    def test_strips_multiline_serde_discriminator(self):
        models, ctx = _make_models(
            {
                "content.rs": _ENUM_FIXTURE,
                "text_content.rs": _TEXT_VARIANT,
                "object_content.rs": _MULTILINE_VARIANT,
            }
        )
        hook_12_strip_variant_discriminators.run(ctx)

        obj = (models / "object_content.rs").read_text(encoding="utf-8")
        # The whole multiline attribute + field + its doc line are gone...
        self.assertNotIn('rename = "contentType"', obj)
        self.assertNotIn("content_type", obj)
        self.assertNotIn("skip_serializing_if", obj)
        self.assertNotIn("The content type discriminator.", obj)
        # ...while the sibling non-discriminator field is untouched.
        self.assertIn("pub object: Option<serde_json::Value>", obj)
        self.assertIn(
            "pub fn new(object: Option<serde_json::Value>) -> ObjectContent", obj
        )
        self.assertNotIn("content_type: None", obj)

    def test_strips_field_param_and_initializer(self):
        models, ctx = _make_models(
            {
                "content.rs": _ENUM_FIXTURE,
                "text_content.rs": _TEXT_VARIANT,
                "object_content.rs": _OBJECT_VARIANT,
            }
        )
        hook_12_strip_variant_discriminators.run(ctx)

        text = (models / "text_content.rs").read_text(encoding="utf-8")
        self.assertNotIn('rename = "contentType"', text)
        self.assertNotIn("content_type", text)
        self.assertIn("pub text: String", text)
        # `new` keeps the non-discriminator param.
        self.assertIn("pub fn new(text: String)", text)
        self.assertIn("TextContent { text }", text)

        obj = (models / "object_content.rs").read_text(encoding="utf-8")
        self.assertNotIn("content_type", obj)
        self.assertIn("pub fn new() -> ObjectContent", obj)

    def test_is_idempotent(self):
        models, ctx = _make_models(
            {
                "content.rs": _ENUM_FIXTURE,
                "text_content.rs": _TEXT_VARIANT,
                "object_content.rs": _OBJECT_VARIANT,
            }
        )
        hook_12_strip_variant_discriminators.run(ctx)
        once = (models / "text_content.rs").read_bytes()
        hook_12_strip_variant_discriminators.run(ctx)
        self.assertEqual((models / "text_content.rs").read_bytes(), once)

    def test_preserves_lf_line_endings(self):
        models, ctx = _make_models(
            {
                "content.rs": _ENUM_FIXTURE,
                "text_content.rs": _TEXT_VARIANT,
                "object_content.rs": _OBJECT_VARIANT,
            }
        )
        hook_12_strip_variant_discriminators.run(ctx)
        self.assertNotIn(b"\r\n", (models / "text_content.rs").read_bytes())

    def test_strips_stale_discriminator_row_from_markdown_doc(self):
        """The variant's checked-in markdown doc must lose the discriminator row even
        when the struct was already stripped in a prior generation, and even when the
        discriminator is a Rust keyword the generator escapes as a raw identifier
        (`r#type`) in Markdown."""
        models, ctx = _make_models(
            {
                "job_result.rs": _KEYWORD_ENUM,
                "job_result_user_task.rs": _STRIPPED_VARIANT,
            }
        )
        docs = ctx.client_dir / "docs"
        docs.mkdir(parents=True)
        doc = (
            "# JobResultUserTask\n\n## Properties\n\n"
            "Name | Type | Description | Notes\n"
            "------------ | ------------- | ------------- | -------------\n"
            "**r#type** | Option<**String**> | The result type discriminator. | [optional]\n"
            "**denied** | Option<**bool**> | Whether the task was denied. | [optional]\n"
        )
        (docs / "JobResultUserTask.md").write_bytes(doc.encode("utf-8"))

        # The struct is already stripped, so its source must be left untouched...
        before = (models / "job_result_user_task.rs").read_bytes()
        hook_12_strip_variant_discriminators.run(ctx)
        self.assertEqual((models / "job_result_user_task.rs").read_bytes(), before)

        # ...but the stale raw-identifier `r#type` row must still be removed from the doc.
        out = (docs / "JobResultUserTask.md").read_text(encoding="utf-8")
        self.assertNotIn("**r#type**", out)
        self.assertIn("**denied**", out)
        # Idempotent: a second run leaves the already-repaired doc untouched.
        once = (docs / "JobResultUserTask.md").read_bytes()
        hook_12_strip_variant_discriminators.run(ctx)
        self.assertEqual((docs / "JobResultUserTask.md").read_bytes(), once)

    def test_maps_rust_keyword_discriminators_to_raw_identifiers(self):
        """The generator escapes a keyword discriminator field as a raw identifier
        (`type` -> `r#type`, `try` -> `r#try`), so the doc-field name the hook strips
        must be raw-mapped too. Non-keyword names pass through unchanged. Guards the
        `try` gap (a reserved keyword the table previously omitted)."""
        rust_ident = hook_12_strip_variant_discriminators._rust_field_ident
        self.assertEqual(rust_ident("type"), "r#type")
        self.assertEqual(rust_ident("try"), "r#try")
        self.assertEqual(rust_ident("match"), "r#match")
        # A non-keyword field name is returned verbatim.
        self.assertEqual(rust_ident("content_type"), "content_type")

    def test_strips_stale_try_keyword_discriminator_row_from_doc(self):
        """A tagged union whose discriminator is the reserved keyword `try` is spelled
        `r#try` by the generator; the stale doc row must still be stripped (regression
        for the keyword-table `try` omission)."""
        enum = (
            "use crate::models;\n"
            "use serde::{Deserialize, Serialize};\n\n"
            "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]\n"
            '#[serde(tag = "try")]\n'
            "pub enum Attempt {\n"
            '    #[serde(rename = "first")]\n'
            "    First(Box<models::AttemptFirst>),\n"
            "}\n"
        )
        variant = (
            "use serde::{Deserialize, Serialize};\n\n"
            "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
            "pub struct AttemptFirst {\n"
            '    #[serde(rename = "label")]\n'
            "    pub label: String,\n"
            "}\n"
        )
        models, ctx = _make_models(
            {"attempt.rs": enum, "attempt_first.rs": variant}
        )
        docs = ctx.client_dir / "docs"
        docs.mkdir(parents=True)
        doc = (
            "# AttemptFirst\n\n## Properties\n\n"
            "Name | Type | Description | Notes\n"
            "------------ | ------------- | ------------- | -------------\n"
            "**r#try** | Option<**String**> | The attempt discriminator. | [optional]\n"
            "**label** | Option<**String**> | A label. | [optional]\n"
        )
        (docs / "AttemptFirst.md").write_bytes(doc.encode("utf-8"))

        hook_12_strip_variant_discriminators.run(ctx)

        out = (docs / "AttemptFirst.md").read_text(encoding="utf-8")
        self.assertNotIn("**r#try**", out)
        self.assertIn("**label**", out)

    def test_leaves_a_non_discriminator_field_alone(self):
        """A struct that is not a tagged-union variant must be untouched."""
        plain = (
            "pub struct Plain {\n"
            '    #[serde(rename = "contentType")]\n'
            "    pub content_type: String,\n"
            "}\n"
        )
        models, ctx = _make_models({"plain.rs": plain})
        hook_12_strip_variant_discriminators.run(ctx)
        self.assertEqual(
            (models / "plain.rs").read_text(encoding="utf-8"), plain
        )


class NoVariantRedeclaresItsTagTest(unittest.TestCase):
    """Class-scoped regression guard over the *real* generated client: no variant
    struct of any `#[serde(tag = ...)]` enum may re-declare its enum's tag.

    This is the invariant issue #41 restores. It is deliberately not pinned to the
    six known enums — a new `oneOf` added upstream, regenerated with the same
    generator bug, would re-introduce exactly this defect and must be caught here.
    """

    def _struct_files(self) -> dict[str, Path]:
        index: dict[str, Path] = {}
        for path in _MODELS_DIR.glob("*.rs"):
            for m in hook_12_strip_variant_discriminators._STRUCT_RE.finditer(
                path.read_text(encoding="utf-8")
            ):
                index[m.group(1)] = path
        return index

    def test_no_tagged_union_variant_redeclares_the_tag(self):
        if not _MODELS_DIR.exists():
            self.skipTest("generated client models are not present")
        struct_files = self._struct_files()
        offenders = []
        unresolved = []
        tagged_seen = False
        for path in _MODELS_DIR.glob("*.rs"):
            text = path.read_text(encoding="utf-8")
            tag_match = _TAG_RE.search(text)
            if not tag_match:
                continue
            tagged_seen = True
            tag = tag_match.group(1)
            for variant in dict.fromkeys(_VARIANT_RE.findall(text)):
                vpath = struct_files.get(variant)
                if vpath is None:
                    # A variant that resolves to no struct file is a coverage hole: the
                    # guard cannot prove that variant does not re-declare its tag, so the
                    # defect could slip back in unseen. Fail instead of skipping silently.
                    unresolved.append(f"{path.name}: variant `{variant}` has no struct file")
                    continue
                if hook_12_strip_variant_discriminators._rename_attr_re(tag).search(
                    vpath.read_text(encoding="utf-8")
                ):
                    offenders.append(f"{vpath.name} re-declares tag `{tag}`")
        self.assertTrue(tagged_seen, "expected at least one #[serde(tag = ...)] enum")
        self.assertEqual(unresolved, [], "tagged-union variant did not resolve to a struct")
        self.assertEqual(offenders, [])


class StdlibVersionFloorTest(unittest.TestCase):
    """The hooks run on whatever interpreter the runner ships, so they may not
    use stdlib signatures newer than that.

    This is a spot guard, not a general one -- it knows about the specific
    too-new signatures that have bitten us, not every 3.13+ API. A general
    check would need a tool like `vermin` wired into CI.
    """

    # `Path.read_text(newline=...)` is 3.13+; ubuntu-latest currently ships 3.12.
    # `Path.open(newline=...)` is the portable spelling.
    TOO_NEW = {("read_text", "newline")}

    def test_no_script_uses_a_too_new_stdlib_signature(self):
        offenders = []
        for py in sorted(_SCRIPTS_DIR.rglob("*.py")):
            tree = ast.parse(py.read_text(encoding="utf-8"), filename=str(py))
            for node in ast.walk(tree):
                if not (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)):
                    continue
                for kw in node.keywords:
                    if (node.func.attr, kw.arg) in self.TOO_NEW:
                        rel = py.relative_to(_REPO_ROOT).as_posix()
                        offenders.append(f"{rel}:{node.lineno} {node.func.attr}({kw.arg}=...)")
        self.assertEqual(offenders, [])


class VersionSkewToleranceTest(unittest.TestCase):
    """`hook_08` makes every property the spec lists in `x-properties-added-in-version`
    deserializable when absent, with no hand-maintained list.

    A miss is invisible at generation time and only shows up in production, as a
    response from an older server failing to deserialize. So the hook must refuse to
    finish quietly when a listed property no longer matches a generated field.
    """

    _HOOK = hook_08_version_skew_tolerance

    @staticmethod
    def _schemas() -> dict:
        return {
            "Base": {
                "type": "object",
                "x-properties-added-in-version": [{"propertyName": "page", "addedInVersion": "8.6"}],
            },
            "WidgetResult": {
                "allOf": [{"$ref": "#/components/schemas/Base"}],
                "x-properties-added-in-version": [
                    {"propertyName": "processName", "addedInVersion": "8.11"},
                    {"propertyName": "tags", "addedInVersionOverride": "8.8"},
                    {"propertyName": "clusterId", "addedInVersion": "8.9"},
                    {"propertyName": "note", "addedInVersion": "8.9"},
                ],
            },
        }

    @staticmethod
    def _spec(schemas: dict) -> dict:
        """`*Result` schemas are responses; `*Request` schemas are request bodies."""
        ok = {
            n: {"content": {"application/json": {"schema": {"$ref": f"#/components/schemas/{n}"}}}}
            for n in schemas
            if n.endswith("Result")
        }
        op: dict = {"responses": ok}
        requests = [n for n in schemas if n.endswith("Request")]
        if requests:
            op["requestBody"] = {
                "content": {
                    "application/json": {
                        "schema": {"oneOf": [{"$ref": f"#/components/schemas/{n}"} for n in requests]}
                    }
                }
            }
        return {
            "paths": {"/widgets": {"post": op}},
            "components": {"schemas": schemas},
        }

    _WIDGET = (
        "pub struct WidgetResult {\n"
        "    /// Generated page doc.\n"
        '    #[serde(rename = "page")]\n'
        "    pub page: Box<models::Page>,\n"
        "    /// Generated name doc.\n"
        '    #[serde(rename = "processName")]\n'
        "    pub process_name: String,\n"
        '    #[serde(rename = "tags")]\n'
        "    pub tags: Vec<String>,\n"
        "    /// Required but nullable: absent still fails without a default.\n"
        "    #[serde(\n"
        '        rename = "clusterId",\n'
        '        deserialize_with = "Option::deserialize"\n'
        "    )]\n"
        "    pub cluster_id: Option<String>,\n"
        "    /// Already optional.\n"
        '    #[serde(rename = "note", skip_serializing_if = "Option::is_none")]\n'
        "    pub note: Option<String>,\n"
        "}\n"
    )

    def _run(self, widget: str | None = None, schemas: dict | None = None) -> tuple[Path, Context]:
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (models / "widget_result.rs").write_text(self._WIDGET if widget is None else widget)
        (models / "base.rs").write_text(
            'pub struct Base {\n    #[serde(rename = "page")]\n    pub page: Box<models::Page>,\n}\n'
        )
        docs = tmp / "docs"
        docs.mkdir()
        (docs / "WidgetResult.md").write_text(
            "Name | Type | Description | Notes\n"
            "------------ | ------------- | ------------- | -------------\n"
            "**page** | **Page** | Generated doc. | \n"
            "**process_name** | **String** | Generated doc. | \n"
            "**tags** | **Vec<String>** | Generated doc. | \n"
            "**cluster_id** | Option<**String**> | Generated doc. | \n"
        )
        schemas = self._schemas() if schemas is None else schemas
        ctx = Context(client_dir=tmp, spec=self._spec(schemas), schemas=schemas)
        self._HOOK.run(ctx)
        return models, ctx

    def _args(self, out: str, wire: str) -> str:
        m = self._HOOK.serde_field(wire).search(out)
        self.assertIsNotNone(m, wire)
        return m.group("args")

    def test_collects_own_and_inherited_properties_from_the_spec(self):
        props = self._HOOK.version_added_properties(self._schemas())
        self.assertEqual(
            props["WidgetResult"],
            {"page": "8.6", "processName": "8.11", "tags": "8.8", "clusterId": "8.9", "note": "8.9"},
        )
        self.assertEqual(props["Base"], {"page": "8.6"})

    def test_finds_response_schemas_through_refs_and_allof(self):
        spec = self._spec(self._schemas())
        self.assertEqual(self._HOOK.response_schemas(spec), {"WidgetResult", "Base"})

    def test_leaves_request_only_schemas_alone(self):
        """A required field is what tells untagged request-union variants apart."""
        schemas = self._schemas()
        schemas["WidgetRequest"] = {
            "x-properties-added-in-version": [{"propertyName": "versionTag", "addedInVersion": "8.11"}]
        }
        spec = self._spec(schemas)
        # The fixture really is referenced, from the operation's request body.
        self.assertIn("requestBody", spec["paths"]["/widgets"]["post"])
        self.assertNotIn("WidgetRequest", self._HOOK.response_schemas(spec))
        self.assertNotIn("WidgetRequest", self._HOOK.response_version_added_properties(spec))
        request_rs = (
            "pub struct WidgetRequest {\n"
            '    #[serde(rename = "versionTag")]\n'
            "    pub version_tag: String,\n"
            "}\n"
        )
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (models / "widget_result.rs").write_text(self._WIDGET)
        (models / "base.rs").write_text(
            'pub struct Base {\n    #[serde(rename = "page")]\n    pub page: Box<models::Page>,\n}\n'
        )
        (models / "widget_request.rs").write_text(request_rs)
        (tmp / "docs").mkdir()
        self._HOOK.run(Context(client_dir=tmp, spec=spec, schemas=schemas))
        self.assertEqual((models / "widget_request.rs").read_text(), request_rs)
        self.assertIn("default", self._args((models / "widget_result.rs").read_text(), "processName"))

    def test_defaults_every_listed_required_field(self):
        models, _ = self._run()
        out = (models / "widget_result.rs").read_text()
        for wire in ("page", "processName", "tags", "clusterId"):
            with self.subTest(wire=wire):
                self.assertRegex(self._args(out, wire), r"\bdefault\b")
        # The nullable-required shape keeps its deserialize_with.
        self.assertIn("Option::deserialize", self._args(out, "clusterId"))
        # An already optional field is left untouched.
        self.assertIn('#[serde(rename = "note", skip_serializing_if = "Option::is_none")]', out)
        self.assertIn("default", self._args((models / "base.rs").read_text(), "page"))

    def test_documents_the_default_in_rustdoc_and_markdown(self):
        models, ctx = self._run()
        out = (models / "widget_result.rs").read_text()
        note = self._HOOK.doc_note("8.11")
        self.assertIn("/// Generated name doc. " + note, out)
        # A field with no doc comment gets one.
        self.assertIn("/// " + self._HOOK.doc_note("8.8") + "\n    #[serde(default, rename = \"tags\")]", out)
        row = next(
            ln for ln in (ctx.client_dir / "docs" / "WidgetResult.md").read_text().split("\n")
            if ln.startswith("**process_name**")
        )
        self.assertIn(note, row.split(" | ")[2])

    def test_is_idempotent(self):
        models, ctx = self._run()
        once = (models / "widget_result.rs").read_text()
        md_once = (ctx.client_dir / "docs" / "WidgetResult.md").read_text()
        self._HOOK.run(ctx)
        self.assertEqual(once, (models / "widget_result.rs").read_text())
        self.assertEqual(md_once, (ctx.client_dir / "docs" / "WidgetResult.md").read_text())

    def test_raises_when_a_listed_field_is_missing(self):
        """The defect class: a property upstream renamed must not skip silently."""
        widget = self._WIDGET.replace('rename = "processName"', 'rename = "renamedAway"')
        with self.assertRaises(RuntimeError) as caught:
            self._run(widget)
        self.assertIn("processName", str(caught.exception))

    def test_raises_when_the_model_file_is_missing(self):
        schemas = self._schemas()
        schemas["GoneResult"] = {"x-properties-added-in-version": [{"propertyName": "x", "addedInVersion": "8.9"}]}
        with self.assertRaises(RuntimeError):
            self._run(schemas=schemas)

    def test_skips_the_tag_of_a_tagged_union_in_the_same_model(self):
        schemas = self._schemas()
        schemas["WidgetResult"]["x-properties-added-in-version"].append(
            {"propertyName": "type", "addedInVersion": "8.9"}
        )
        self._run('#[serde(tag = "type")]\n' + self._WIDGET, schemas=schemas)  # does not raise

    def test_an_unrelated_union_discriminator_does_not_hide_a_missing_field(self):
        schemas = self._schemas()
        schemas["WidgetResult"]["x-properties-added-in-version"].append(
            {"propertyName": "type", "addedInVersion": "8.9"}
        )
        schemas["Union"] = {"discriminator": {"propertyName": "type"}}
        with self.assertRaises(RuntimeError) as caught:
            self._run(schemas=schemas)
        self.assertIn("'type'", str(caught.exception))

    def _run_with_extra(self, field_decl: str, prop: dict, extra_files: dict | None = None):
        schemas = self._schemas()
        schemas["WidgetResult"]["properties"] = {"extra": prop}
        schemas["WidgetResult"]["x-properties-added-in-version"].append(
            {"propertyName": "extra", "addedInVersion": "8.10"}
        )
        widget = self._WIDGET[:-2] + '    #[serde(rename = "extra")]\n    pub extra: ' + field_decl + ",\n}\n"
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (models / "widget_result.rs").write_text(widget)
        (models / "base.rs").write_text(
            'pub struct Base {\n    #[serde(rename = "page")]\n    pub page: Box<models::Page>,\n}\n'
        )
        for name, body in (extra_files or {}).items():
            (models / name).write_text(body)
        ctx = Context(client_dir=tmp, spec=self._spec(schemas), schemas=schemas)
        self._HOOK.run(ctx)
        out = (models / "widget_result.rs").read_text()
        self._HOOK.run(ctx)
        self.assertEqual(out, (models / "widget_result.rs").read_text(), "not idempotent")
        return out

    def test_an_omitted_field_takes_the_spec_default_not_zero(self):
        out = self._run_with_extra("i32", {"type": "integer", "default": 50})
        self.assertIn('default = "default_extra"', self._args(out, "extra"))
        self.assertIn("fn default_extra() -> i32 {\n    50\n}", out)

    def test_an_omitted_enum_takes_unspecified_not_its_first_value(self):
        enum_rs = (
            "pub enum EventEnum {\n"
            '    #[serde(rename = "ASSIGNING")]\n    Assigning,\n'
            '    #[serde(rename = "UNSPECIFIED")]\n    Unspecified,\n}\n'
        )
        schemas_enum = {"type": "string", "enum": ["ASSIGNING", "UNSPECIFIED"]}
        self.assertEqual(schemas_enum["enum"][0], "ASSIGNING")
        out = self._run_with_extra(
            "models::EventEnum", {"allOf": [schemas_enum]}, {"event_enum.rs": enum_rs}
        )
        self.assertIn("fn default_extra() -> models::EventEnum {\n    models::EventEnum::Unspecified\n}", out)

    def test_an_omitted_enum_without_unspecified_takes_unknown(self):
        enum_rs = (
            "pub enum StateEnum {\n"
            '    #[serde(rename = "ACTIVE")]\n    Active,\n'
            '    #[serde(rename = "UNKNOWN")]\n    Unknown,\n}\n'
        )
        schemas_enum = {"type": "string", "enum": ["ACTIVE", "UNKNOWN"]}
        out = self._run_with_extra(
            "models::StateEnum", {"allOf": [schemas_enum]}, {"state_enum.rs": enum_rs}
        )
        self.assertIn("fn default_extra() -> models::StateEnum {\n    models::StateEnum::Unknown\n}", out)

    def test_collects_and_resolves_properties_of_inline_allof_branches(self):
        schemas = {
            "Batch": {
                "allOf": [
                    {
                        "type": "object",
                        "properties": {"created": {"type": "integer", "default": 7}},
                        "x-properties-added-in-version": [
                            {"propertyName": "created", "addedInVersionOverride": "8.7"}
                        ],
                    }
                ]
            }
        }
        self.assertEqual(self._HOOK.version_added_properties(schemas), {"Batch": {"created": "8.7"}})
        self.assertEqual(
            self._HOOK.property_schema(schemas, "Batch", "created"),
            {"type": "integer", "default": 7},
        )

    def test_collects_and_resolves_properties_of_nested_inline_allof_branches(self):
        schemas = {
            "Batch": {
                "allOf": [
                    {
                        "allOf": [
                            {
                                "type": "object",
                                "properties": {"created": {"type": "integer", "default": 7}},
                                "x-properties-added-in-version": [
                                    {"propertyName": "created", "addedInVersion": "8.8"}
                                ],
                            }
                        ]
                    }
                ]
            }
        }
        self.assertEqual(self._HOOK.version_added_properties(schemas), {"Batch": {"created": "8.8"}})
        self.assertEqual(
            self._HOOK.property_schema(schemas, "Batch", "created"),
            {"type": "integer", "default": 7},
        )

    def test_a_plain_field_keeps_the_type_default(self):
        out = self._run_with_extra("String", {"type": "string"})
        self.assertRegex(self._args(out, "extra"), r"^default, ")
        self.assertNotIn("fn default_extra", out)


class VersionSkewIsOptionalTest(unittest.TestCase):
    """`is_optional` reads `default` only as a Serde argument, never inside a quoted value."""

    def test_rename_to_default_is_not_a_serde_default(self):
        hook = hook_08_version_skew_tolerance
        self.assertFalse(hook.is_optional('rename = "default"', "String"))
        self.assertTrue(hook.is_optional('rename = "default", default', "String"))
        self.assertTrue(hook.is_optional('default, rename = "default"', "String"))
        self.assertFalse(hook.is_optional('rename = "x", deserialize_with = "Option::deserialize"', "Option<String>"))
        self.assertTrue(hook.is_optional('rename = "default"', "Option<String>"))


class GeneratedVersionAddedFieldsTest(unittest.TestCase):
    """Every response-schema property the bundled spec lists in
    `x-properties-added-in-version` is optional on the wire in the committed generated models (an `Option<T>` that
    tolerates an absent key, or `#[serde(default)]`)."""

    def test_every_version_added_property_is_optional(self):
        spec = json.loads((_REPO_ROOT / "external-spec/bundled/rest-api.bundle.json").read_text())
        schemas = spec["components"]["schemas"]
        hook = hook_08_version_skew_tolerance
        models = _REPO_ROOT / "client/src/models"
        checked, offenders = 0, []
        for name, props in hook.response_version_added_properties(spec).items():
            path = models / f"{snake_case(name)}.rs"
            self.assertTrue(path.exists(), f"{name}: {path.name} missing")
            text = path.read_text()
            for wire in props:
                m = hook.serde_field(wire).search(text)
                if m is None:
                    self.assertTrue(hook.is_union_tag(text, wire), f"{name}.{wire} not generated")
                    continue
                checked += 1
                if not hook.is_optional(m.group("args"), m.group("ty")):
                    offenders.append(f"{name}.{wire}")
        self.assertGreater(checked, 100)
        self.assertEqual(offenders, [])


class VersionSkewKeepsUntaggedVariantSelectionTest(unittest.TestCase):
    """Hook 08's defaults never let an earlier variant of a `#[serde(untagged)]` enum accept JSON
    that only a later variant accepted before. Serde picks the first variant that decodes, so a
    newly defaultable required field there would silently change which variant is selected."""

    # rustfmt may put a long boxed payload on its own line, so allow whitespace inside the parens.
    _VARIANT = re.compile(r"^ {4}\w+\(\s*(?:Box<)?models::(\w+)>?,?\s*\),?$", re.M)
    _FIELD = re.compile(
        r"((?:[ \t]*///[^\n]*\n)*)[ \t]*#\[serde\(([^\]]*?)\)\]\s*pub \w+: ([^\n]+),", re.S
    )

    def _fields(self, models: Path, name: str):
        path = models / f"{snake_case(name)}.rs"
        if not path.exists() or "pub struct" not in path.read_text():
            return None
        out = {}
        for doc, args, ty in self._FIELD.findall(path.read_text()):
            wire = re.search(r'rename = "([^"]+)"', args)
            if not wire:
                continue
            optional = hook_08_version_skew_tolerance.is_optional(args, ty)
            out[wire.group(1)] = (optional, "may omit this field" in doc)
        return out

    def test_no_untagged_variant_widened_by_a_version_skew_default(self):
        models = _REPO_ROOT / "client/src/models"
        checked, offenders = 0, []
        for path in sorted(models.glob("*.rs")):
            text = path.read_text()
            if "#[serde(untagged)]" not in text:
                continue
            variants = [self._fields(models, n) for n in self._VARIANT.findall(text)]
            variants = [v for v in variants if v is not None]
            for i, earlier in enumerate(variants):
                checked += 1
                now = {k for k, (opt, _) in earlier.items() if not opt}
                before = now | {k for k, (_, hooked) in earlier.items() if hooked}
                for later in variants[i + 1 :]:
                    # Keys every payload the later variant accepted before the hook must carry.
                    later_req = {k for k, (opt, hooked) in later.items() if not opt or hooked}
                    # A payload with exactly `later_req | now` reaches the later variant before
                    # the hook but now decodes as the earlier one unless it already had to.
                    if not before <= later_req | now:
                        offenders.append(path.name)
        self.assertGreater(checked, 50)
        self.assertEqual(offenders, [])


class SemanticFieldTypesTest(unittest.TestCase):
    """`hook_02` rewrites a collapsed `String` field back to its semantic newtype,
    in every optionality shape the generator emits — including the nested
    `Option<Option<String>>` it uses for a field that is both optional and nullable."""

    def _rewrite(self, content: str) -> str:
        out, _ = hook_02_semantic_field_types._rewrite_field(
            content, "job_lease_token", "models::JobLeaseToken", is_array=False
        )
        return out

    def test_rewrites_every_emitted_optionality_shape(self):
        for shape, expected in (
            ("String", "models::JobLeaseToken"),
            ("Option<String>", "Option<models::JobLeaseToken>"),
            ("Option<Option<String>>", "Option<Option<models::JobLeaseToken>>"),
        ):
            with self.subTest(shape=shape):
                out = self._rewrite(
                    f"    pub job_lease_token: {shape},\n"
                    f"    pub fn new(job_lease_token: {shape}) -> Self {{}}\n"
                )
                self.assertIn(f"pub job_lease_token: {expected},", out)
                self.assertIn(f"new(job_lease_token: {expected})", out)

    def test_leaves_a_nested_optional_of_another_type_alone(self):
        content = "    pub job_lease_token: Option<Option<i64>>,\n"
        self.assertEqual(self._rewrite(content), content)


class NoSemanticFieldLeftAsStringTest(unittest.TestCase):
    """Class-scoped regression guard over the *real* generated client: no field whose
    spec property resolves to a semantic type may survive as a bare `String`.

    This is the invariant issue #45 restores. It is deliberately not pinned to the
    nested-optional shape that prompted it — a field the generator wraps in some other
    shape `hook_02`'s table does not know about would drop out of the Domain Type
    System just as silently, and must be caught here.
    """

    _SPEC = _REPO_ROOT / "external-spec" / "bundled" / "rest-api.bundle.json"

    def _real_field_map(self) -> dict:
        ctx = Context.build(
            client_dir=_REPO_ROOT / "client", spec_path=self._SPEC, metadata_path=None
        )
        return hook_02_semantic_field_types._build_field_map(ctx)

    def test_no_semantic_field_is_generated_as_a_bare_string(self):
        if not _MODELS_DIR.exists() or not self._SPEC.exists():
            self.skipTest("generated client models or bundled spec are not present")
        field_map = self._real_field_map()
        self.assertTrue(field_map, "expected the spec to mark at least one semantic field")

        offenders = []
        checked = 0
        for path in sorted(_MODELS_DIR.glob("*.rs")):
            if path.name in ("mod.rs", "camunda_keys.rs"):
                continue
            text = path.read_text(encoding="utf-8")
            m = hook_12_strip_variant_discriminators._STRUCT_RE.search(text)
            if not m:
                continue
            fields = field_map.get(m.group(1))
            if not fields:
                continue
            for snake in fields:
                decl = re.search(r"pub %s: (?P<ty>[^,\n]+)," % re.escape(snake), text)
                if decl is None:
                    continue
                checked += 1
                # `\b` on both sides so a branded filter type (`models::StringFilterProperty`)
                # is not mistaken for an unbranded `String`.
                if re.search(r"\bString\b", decl.group("ty")):
                    offenders.append(f"{path.name}: `{snake}: {decl.group('ty')}`")
        self.assertTrue(checked, "guard resolved no semantic fields in the generated models")
        self.assertEqual(offenders, [])


class PresentWhenHookTest(unittest.TestCase):
    """`hook_13` derives the `x-present-when` couplings the runtime enforces. These tests
    execute the hook itself — the runtime guard only compares the committed table with the
    spec, so without them a regression in multi-marker emission, malformed-marker rejection,
    escaping, or idempotency would pass until regeneration drift is noticed."""

    @staticmethod
    def _schema_with_marker(marker) -> dict:
        return {"Resp": {"properties": {"tok": {"type": "string", "x-present-when": marker}}}}

    def test_derives_multiple_markers_sorted(self):
        schemas = {
            "Beta": {"properties": {"b": {"x-present-when": {"request": "flagB", "equals": True}}}},
            "Alpha": {
                "properties": {
                    "z": {"x-present-when": {"request": "flagZ", "equals": True}},
                    "a": {"x-present-when": {"request": "flagA", "equals": True}},
                }
            },
        }
        # Sorted by schema then field, so the emitted table is stable across regenerations.
        self.assertEqual(
            hook_13_present_when.derive_couplings(schemas),
            [("Alpha", "a", "flagA"), ("Alpha", "z", "flagZ"), ("Beta", "b", "flagB")],
        )

    def test_ignores_fields_without_a_marker(self):
        schemas = {
            "Resp": {
                "properties": {
                    "plain": {"type": "string"},
                    "tok": {"x-present-when": {"request": "withLease", "equals": True}},
                }
            }
        }
        self.assertEqual(
            hook_13_present_when.derive_couplings(schemas), [("Resp", "tok", "withLease")]
        )

    def test_rejects_every_malformed_marker_shape(self):
        # Each shape is a different way the marker can be wrong; all must fail loudly rather
        # than be silently dropped (which would retire the runtime guard for that field).
        for label, marker in (
            ("explicit null", None),
            ("not an object", "withLease"),
            ("missing request", {"equals": True}),
            ("empty request", {"request": "", "equals": True}),
            ("non-string request", {"request": 1, "equals": True}),
            ("equals not true", {"request": "withLease", "equals": False}),
            ("equals missing", {"request": "withLease"}),
        ):
            with self.subTest(shape=label):
                with self.assertRaises(SystemExit):
                    hook_13_present_when.derive_couplings(self._schema_with_marker(marker))

    def test_empty_result_is_an_error(self):
        # A spec with no markers at all must fail rather than emit an empty table, which
        # would silently retire the guards built on it.
        with self.assertRaises(SystemExit):
            hook_13_present_when.derive_couplings({"Resp": {"properties": {"x": {"type": "string"}}}})

    def test_render_escapes_quotes_and_backslashes(self):
        out = hook_13_present_when.render([("Sch", 'fie"ld', "fl\\ag")])
        self.assertIn(r'response_field: "fie\"ld",', out)
        self.assertIn(r'request_flag: "fl\\ag",', out)

    def test_run_is_idempotent(self):
        tmp = Path(tempfile.mkdtemp())
        (tmp / "src" / "runtime").mkdir(parents=True)
        ctx = Context(
            client_dir=tmp / "client",
            spec={},
            schemas=self._schema_with_marker({"request": "withLease", "equals": True}),
        )
        hook_13_present_when.run(ctx)
        first = (tmp / "src" / "runtime" / "present_when_generated.rs").read_bytes()
        hook_13_present_when.run(ctx)
        second = (tmp / "src" / "runtime" / "present_when_generated.rs").read_bytes()
        self.assertEqual(first, second)
        self.assertIn(b'response_schema: "Resp"', first)


_APIS_DIR = _REPO_ROOT / "client" / "src" / "apis"


class OperationServersHookTest(unittest.TestCase):
    """`hook_16` routes path items with their own root-level `servers` entry (the
    `/cluster/v2/*` cluster-admin operations) around the top-level `/v2` base path —
    the defect class from issue #72 (`GET /v2/cluster/v2/topology`)."""

    _SPEC = {
        "servers": [{"url": "{schema}://{host}:{port}/v2"}],
        "paths": {
            "/cluster/v2/topology": {
                "servers": [{"url": "{schema}://{host}:{port}"}],
                "get": {"operationId": "getClusterTopology"},
            },
            "/cluster/v2/backups/runtime/{backupId}": {
                "servers": [{"url": "{schema}://{host}:{port}"}],
                "get": {"operationId": "getRuntimeBackupAsClusterAdmin"},
            },
            "/topology": {"get": {"operationId": "getTopology"}},
        },
    }

    _CONFIGURATION_RS = (
        "pub struct Configuration {\n"
        "}\n"
        "\n"
        "impl Default for Configuration {\n"
        "    fn default() -> Self {\n"
        "        Configuration {\n"
        "        }\n"
        "    }\n"
        "}\n"
    )

    def _run_hook(self, files: dict[str, str]) -> Path:
        tmp = Path(tempfile.mkdtemp())
        apis = tmp / "src" / "apis"
        apis.mkdir(parents=True)
        (apis / "configuration.rs").write_text(self._CONFIGURATION_RS)
        for name, body in files.items():
            (apis / name).write_bytes(body.encode("utf-8"))
        ctx = Context(client_dir=tmp, spec=self._SPEC, schemas={})
        hook_16_operation_servers.run(ctx)
        return apis

    def test_derives_only_the_overridden_paths(self):
        ctx = Context(client_dir=Path("."), spec=self._SPEC, schemas={})
        self.assertEqual(
            hook_16_operation_servers._root_server_paths(ctx),
            ["/cluster/v2/backups/runtime/{backupId}", "/cluster/v2/topology"],
        )

    def test_rewrites_single_and_multi_line_call_sites(self):
        apis = self._run_hook(
            {
                "cluster_api.rs": (
                    'let uri_str = format!("{}/cluster/v2/topology", configuration.base_path);\n'
                    "let uri_str = format!(\n"
                    '    "{}/cluster/v2/backups/runtime/{backupId}",\n'
                    "    configuration.base_path,\n"
                    "    backupId = params.backup_id\n"
                    ");\n"
                    # A non-overridden path keeps the plain base path.
                    'let uri_str = format!("{}/topology", configuration.base_path);\n'
                )
            }
        )
        text = (apis / "cluster_api.rs").read_text()
        self.assertIn(
            'configuration.operation_base_path("/cluster/v2/topology"));', text
        )
        self.assertIn(
            'configuration.operation_base_path("/cluster/v2/backups/runtime/{backupId}"),',
            text,
        )
        self.assertIn(
            'format!("{}/topology", configuration.base_path);', text
        )
        self.assertNotIn("configuration.base_path,\n", text.split("/topology")[0])

    def test_adds_the_helper_listing_every_overridden_path(self):
        apis = self._run_hook({"cluster_api.rs": ""})
        config = (apis / "configuration.rs").read_text()
        self.assertIn("pub fn operation_base_path(&self, operation_path: &str) -> &str", config)
        self.assertIn('"/cluster/v2/topology",', config)
        self.assertIn('"/cluster/v2/backups/runtime/{backupId}",', config)
        self.assertIn('strip_suffix("/v2")', config)

    def test_adds_the_exact_address_field_and_gates_the_strip_on_it(self):
        # CAMUNDA_REST_ADDRESS_EXACT forwards the configured gateway address verbatim;
        # a trailing `/v2` there is proxy-owned, so the helper must preserve it.
        apis = self._run_hook({"cluster_api.rs": ""})
        config = (apis / "configuration.rs").read_text()
        self.assertIn("pub rest_address_exact: bool,", config)
        self.assertIn("rest_address_exact: false,", config)
        self.assertIn("&& !self.rest_address_exact", config)

    def test_exact_field_insertion_is_idempotent(self):
        apis = self._run_hook({"cluster_api.rs": ""})
        first = (apis / "configuration.rs").read_bytes()
        ctx = Context(client_dir=apis.parent.parent, spec=self._SPEC, schemas={})
        hook_16_operation_servers.run(ctx)
        second = (apis / "configuration.rs").read_bytes()
        self.assertEqual(first, second)
        self.assertEqual(second.count(b"pub rest_address_exact: bool,"), 1)
        self.assertEqual(second.count(b"rest_address_exact: false,"), 1)

    def test_is_idempotent(self):
        apis = self._run_hook(
            {
                "cluster_api.rs": (
                    'let uri_str = format!("{}/cluster/v2/topology", configuration.base_path);\n'
                )
            }
        )
        first = (apis / "cluster_api.rs").read_bytes()
        first_cfg = (apis / "configuration.rs").read_bytes()
        ctx = Context(client_dir=apis.parent.parent, spec=self._SPEC, schemas={})
        hook_16_operation_servers.run(ctx)
        self.assertEqual((apis / "cluster_api.rs").read_bytes(), first)
        self.assertEqual((apis / "configuration.rs").read_bytes(), first_cfg)

    def test_raises_when_the_spec_drops_the_override(self):
        tmp = Path(tempfile.mkdtemp())
        (tmp / "src" / "apis").mkdir(parents=True)
        ctx = Context(client_dir=tmp, spec={"paths": {}}, schemas={})
        with self.assertRaises(RuntimeError):
            hook_16_operation_servers.run(ctx)


class GeneratedClusterAdminBasePathTest(unittest.TestCase):
    """Structural guard over the committed generated client: every `/cluster/v2/*`
    call site must go through `operation_base_path`, and no other call site may.
    Runs against the real generated output so a silent stop-firing is caught without
    regenerating."""

    def test_every_cluster_admin_call_site_uses_the_override(self):
        if not _APIS_DIR.exists():
            self.skipTest("generated client apis are not present")
        offenders = []
        sites = 0
        for path in sorted(_APIS_DIR.glob("*_api.rs")):
            lines = path.read_text(encoding="utf-8").splitlines()
            for i, line in enumerate(lines):
                if '"{}/cluster/v2' not in line:
                    continue
                sites += 1
                # The base-path expression follows the format string: same line in the
                # single-line form, next line in the rustfmt-wrapped form.
                window = line + (lines[i + 1] if i + 1 < len(lines) else "")
                if "operation_base_path" not in window:
                    offenders.append(f"{path.name}: {line.strip()}")
                if "configuration.base_path" in window:
                    offenders.append(f"{path.name}: still uses base_path: {line.strip()}")
            for i, line in enumerate(lines):
                if "operation_base_path" in line and "/cluster/v2" not in line:
                    offenders.append(
                        f"{path.name}: override used for a non-cluster path: {line.strip()}"
                    )
        self.assertGreater(sites, 0, "guard found no /cluster/v2 call sites")
        self.assertEqual(offenders, [])

    def test_configuration_lists_every_spec_overridden_path(self):
        config = _APIS_DIR / "configuration.rs"
        if not config.exists():
            self.skipTest("generated client apis are not present")
        import json

        spec = json.loads(
            (_REPO_ROOT / "external-spec" / "bundled" / "rest-api.bundle.json").read_text()
        )
        ctx = Context(client_dir=_REPO_ROOT / "client", spec=spec, schemas={})
        expected = hook_16_operation_servers._root_server_paths(ctx)
        text = config.read_text(encoding="utf-8")
        missing = [p for p in expected if f'"{p}",' not in text]
        self.assertEqual(missing, [], "configuration.rs is stale — run make generate")

_ERROR_API_FIXTURE = (
    "/// struct for typed errors of method [`cancel`]\n"
    "#[derive(Debug, Clone, Serialize, Deserialize)]\n"
    "#[serde(untagged)]\n"
    "pub enum CancelError {\n"
    "    Status400(models::ProblemDetail),\n"
    "    Status409(models::ProblemDetail),\n"
    "    Status500(),\n"
    "    UnknownValue(serde_json::Value),\n"
    "}\n"
    "\n"
    "pub async fn cancel() -> Result<(), Error<CancelError>> {\n"
    "    let status = resp.status();\n"
    "    let content = resp.text().await?;\n"
    # The rustfmt-wrapped shape: the committed tree is formatted, fresh output is not.
    "    let entity: Option<CancelError> =\n"
    "        serde_json::from_str(&content).ok();\n"
    "}\n"
)


class ErrorStatusDispatchTest(unittest.TestCase):
    """`hook_14` makes every error enum decode by HTTP status instead of payload shape."""

    def _run_hook(self, source: str) -> tuple[Path, Context]:
        tmp = Path(tempfile.mkdtemp())
        apis = tmp / "src" / "apis"
        apis.mkdir(parents=True)
        (apis / "x_api.rs").write_bytes(source.encode("utf-8"))
        ctx = Context(client_dir=tmp, spec={}, schemas={})
        hook_14_error_status_dispatch.run(ctx)
        return apis / "x_api.rs", ctx

    def test_maps_each_status_to_its_variant_and_rewrites_the_decode(self):
        path, _ = self._run_hook(_ERROR_API_FIXTURE)
        out = path.read_text(encoding="utf-8")
        self.assertIn("400 => serde_json::from_str(content).ok().map(Self::Status400),", out)
        self.assertIn("409 => serde_json::from_str(content).ok().map(Self::Status409),", out)
        self.assertIn("500 => Some(Self::Status500()),", out)
        self.assertIn(
            "let entity: Option<CancelError> = "
            "CancelError::from_response(status.as_u16(), &content);",
            out,
        )
        self.assertNotIn("serde_json::from_str(&content).ok()", out)

    def test_is_idempotent(self):
        path, ctx = self._run_hook(_ERROR_API_FIXTURE)
        once = path.read_bytes()
        hook_14_error_status_dispatch.run(ctx)
        self.assertEqual(path.read_bytes(), once)

    def test_preserves_lf_line_endings(self):
        path, _ = self._run_hook(_ERROR_API_FIXTURE)
        self.assertNotIn(b"\r\n", path.read_bytes())

    def test_rejects_unsupported_variant_shapes(self):
        for label, variant in (
            ("status range", "    Status4XX(models::ProblemDetail),\n"),
            ("default response", "    DefaultResponse(models::ProblemDetail),\n"),
        ):
            with self.subTest(shape=label), self.assertRaises(SystemExit):
                self._run_hook(
                    _ERROR_API_FIXTURE.replace("    Status500(),\n", variant)
                )

    def test_rejects_an_enum_without_an_unknown_value_fallback(self):
        with self.assertRaises(SystemExit):
            self._run_hook(
                _ERROR_API_FIXTURE.replace("    UnknownValue(serde_json::Value),\n", "")
            )


class EveryErrorEnumDecodesByStatusTest(unittest.TestCase):
    """Class-scoped regression guard over the *real* generated client for issue #59:
    every operation error enum must decode by HTTP status, mapping each declared
    `StatusNNN` to arm `NNN`, and its decode site must go through that mapping.

    Parses the tree independently of `hook_14`'s regexes so a hook that silently stops
    matching cannot also blind the guard.
    """

    _ENUM = re.compile(r"^pub enum (\w+Error) \{\n(.*?)^\}", re.M | re.S)
    _SIGNATURE = "pub fn from_response(status: u16, content: &str) -> Option<Self>"

    def test_every_error_enum_decodes_by_status(self):
        if not _APIS_DIR.exists():
            self.skipTest("generated client apis are not present")
        offenders = []
        enums = 0
        for path in sorted(_APIS_DIR.glob("*.rs")):
            text = path.read_text(encoding="utf-8")
            names = set()
            for m in self._ENUM.finditer(text):
                name, body = m.group(1), m.group(2)
                names.add(name)
                enums += 1
                declared = sorted(re.findall(r"^\s+Status(\d+)\(", body, re.M))
                impl = re.search(r"^impl %s \{\n(.*?)^\}" % name, text, re.M | re.S)
                if impl is None or self._SIGNATURE not in impl.group(1):
                    offenders.append(f"{path.name}: {name} has no from_response")
                    continue
                arms = re.findall(r"^\s+(\d+) => .*?Self::Status(\d+)\b", impl.group(1), re.M)
                if any(code != variant for code, variant in arms):
                    offenders.append(f"{path.name}: {name} maps a status to another variant")
                if sorted(code for code, _ in arms) != declared:
                    offenders.append(f"{path.name}: {name} arms do not match its variants")
                sites = [
                    re.sub(r"\s+", "", s).replace(",)", ")")
                    for s in re.findall(r"let entity: Option<%s> =(.*?);" % name, text, re.S)
                ]
                if sites != [f"{name}::from_response(status.as_u16(),&content)"]:
                    offenders.append(f"{path.name}: {name} decode sites {sites}")
            for site in re.findall(r"let entity: Option<(\w+)>", text):
                if site not in names:
                    offenders.append(f"{path.name}: decode site for unparsed enum {site}")
        self.assertGreater(enums, 0, "guard found no error enums in the generated apis")
        self.assertEqual(offenders, [])


_DATETIME_API_FIXTURE = (
    "pub struct GetGlobalJobStatisticsParams {\n"
    "    pub from: chrono::DateTime<chrono::FixedOffset>,\n"
    "    pub to: chrono::DateTime<chrono::FixedOffset>,\n"
    "    pub job_type: Option<String>,\n"
    "}\n"
    "\n"
    "pub async fn get_global_job_statistics() {\n"
    '    req_builder = req_builder.query(&[("from", &params.from.to_string())]);\n'
    '    req_builder = req_builder.query(&[("to", &params.to.to_string())]);\n'
    "    if let Some(ref param_value) = params.job_type {\n"
    '        req_builder = req_builder.query(&[("jobType", &param_value.to_string())]);\n'
    "    }\n"
    "}\n"
)

_OPTIONAL_DATETIME_API_FIXTURE = (
    "pub struct GetThingParams {\n"
    "    pub after: Option<chrono::DateTime<chrono::FixedOffset>>,\n"
    "}\n"
    "\n"
    "pub async fn get_thing() {\n"
    "    if let Some(ref param_value) = params.after {\n"
    '        req_builder = req_builder.query(&[("after", &param_value.to_string())]);\n'
    "    }\n"
    "}\n"
)

# An optional date-time query param immediately followed by an optional String query param.
# Both guards reuse the `param_value` binding, so a span-crossing match would latch the
# date-time field name onto the String guard's `.to_string()` on a re-run (issue: hook
# rerun corrupts an adjacent optional String query).
_OPTIONAL_DATETIME_THEN_STRING_API_FIXTURE = (
    "pub struct GetThingParams {\n"
    "    pub after: Option<chrono::DateTime<chrono::FixedOffset>>,\n"
    "    pub name: Option<String>,\n"
    "}\n"
    "\n"
    "pub async fn get_thing() {\n"
    "    if let Some(ref param_value) = params.after {\n"
    '        req_builder = req_builder.query(&[("after", &param_value.to_string())]);\n'
    "    }\n"
    "    if let Some(ref param_value) = params.name {\n"
    '        req_builder = req_builder.query(&[("name", &param_value.to_string())]);\n'
    "    }\n"
    "}\n"
)


class Rfc3339DatetimeQueryTest(unittest.TestCase):
    """`hook_15` serializes date-time query params with `.to_rfc3339()`."""

    def _run_hook(self, source: str) -> tuple[Path, Context]:
        tmp = Path(tempfile.mkdtemp())
        apis = tmp / "src" / "apis"
        apis.mkdir(parents=True)
        (apis / "x_api.rs").write_bytes(source.encode("utf-8"))
        ctx = Context(client_dir=tmp, spec={}, schemas={})
        hook_15_rfc3339_datetime_query.run(ctx)
        return apis / "x_api.rs", ctx

    def test_rewrites_required_datetime_query_params(self):
        path, _ = self._run_hook(_DATETIME_API_FIXTURE)
        out = path.read_text(encoding="utf-8")
        self.assertIn('("from", &params.from.to_rfc3339())', out)
        self.assertIn('("to", &params.to.to_rfc3339())', out)

    def test_leaves_non_datetime_query_params_alone(self):
        path, _ = self._run_hook(_DATETIME_API_FIXTURE)
        out = path.read_text(encoding="utf-8")
        self.assertIn('("jobType", &param_value.to_string())', out)

    def test_rewrites_optional_datetime_query_params(self):
        path, _ = self._run_hook(_OPTIONAL_DATETIME_API_FIXTURE)
        out = path.read_text(encoding="utf-8")
        self.assertIn('("after", &param_value.to_rfc3339())', out)

    def test_leaves_adjacent_optional_string_query_alone(self):
        path, _ = self._run_hook(_OPTIONAL_DATETIME_THEN_STRING_API_FIXTURE)
        out = path.read_text(encoding="utf-8")
        self.assertIn('("after", &param_value.to_rfc3339())', out)
        self.assertIn('("name", &param_value.to_string())', out)

    def test_is_idempotent_with_optional_datetime_then_string(self):
        path, ctx = self._run_hook(_OPTIONAL_DATETIME_THEN_STRING_API_FIXTURE)
        once = path.read_bytes()
        hook_15_rfc3339_datetime_query.run(ctx)
        twice = path.read_bytes()
        self.assertEqual(twice, once)
        out = twice.decode("utf-8")
        self.assertIn('("after", &param_value.to_rfc3339())', out)
        # The adjacent optional String must survive a re-run uncorrupted.
        self.assertIn('("name", &param_value.to_string())', out)
        self.assertNotIn('("name", &param_value.to_rfc3339())', out)

    def test_is_idempotent(self):
        path, ctx = self._run_hook(_DATETIME_API_FIXTURE)
        once = path.read_bytes()
        hook_15_rfc3339_datetime_query.run(ctx)
        self.assertEqual(path.read_bytes(), once)

    def test_preserves_lf_line_endings(self):
        path, _ = self._run_hook(_DATETIME_API_FIXTURE)
        self.assertNotIn(b"\r\n", path.read_bytes())


class EveryDatetimeQueryParamIsRfc3339Test(unittest.TestCase):
    """Regression guard over the *real* generated client for issue #73: no date-time
    query param may serialize via `.to_string()` (chrono's non-RFC-3339 Display form)."""

    def test_no_datetime_query_param_uses_to_string(self):
        if not _APIS_DIR.exists():
            self.skipTest("generated client apis are not present")
        offenders = []
        checked = 0
        for path in sorted(_APIS_DIR.glob("*.rs")):
            text = path.read_text(encoding="utf-8")
            datetime_fields = set(
                re.findall(r"pub (\w+): (?:Option<)?chrono::DateTime", text)
            )
            for field in datetime_fields:
                checked += 1
                if re.search(
                    r'query\(&\[\("[^"]+", &params\.%s\.to_string\(\)\)\]\)' % re.escape(field),
                    text,
                ):
                    offenders.append(f"{path.name}: params.{field} query uses to_string()")
        self.assertGreater(checked, 0, "guard found no date-time query params in the generated apis")
        self.assertEqual(offenders, [])


class ScalarAllOfWrappersHookTest(unittest.TestCase):
    """`hook_17` rewrites enum-backed `*ExactMatch` empty structs as transparent newtypes.

    The hooks run on **unformatted** generator output (post-processing precedes
    `cargo fmt` in `scripts/generate.sh`), so the detector must fire on the generator's
    `pub struct Foo {\\n}` form, not only the post-format collapsed `pub struct Foo {}`.
    A literal match on the formatted form silently skips every wrapper on a normal
    regeneration and lets the broken empty models survive.
    """

    def _run_hook(self, model_text: str) -> str:
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (models / "protection_mode_exact_match.rs").write_bytes(model_text.encode("utf-8"))
        schemas = {
            "ProtectionModeEnum": {"type": "string", "enum": ["REDACT", "NONE"]},
            "ProtectionModeExactMatch": {"allOf": [{"$ref": "#/components/schemas/ProtectionModeEnum"}]},
        }
        ctx = Context(client_dir=tmp, spec={}, schemas=schemas)
        hook_17_scalar_allof_wrappers.run(ctx)
        return (models / "protection_mode_exact_match.rs").read_text(encoding="utf-8")

    def test_rewrites_unformatted_empty_struct(self):
        # The generator's raw output: an open brace, no fields, a close brace on its own
        # line. This is what the hook actually sees before `cargo fmt` runs.
        out = self._run_hook("pub struct ProtectionModeExactMatch {\n}\n")
        self.assertIn("#[serde(transparent)]", out)
        self.assertIn("pub struct ProtectionModeExactMatch(pub models::ProtectionModeEnum);", out)

    def test_rewrites_formatted_empty_struct(self):
        # The collapsed form must keep working too (e.g. an already-formatted tree).
        out = self._run_hook("pub struct ProtectionModeExactMatch {}\n")
        self.assertIn("pub struct ProtectionModeExactMatch(pub models::ProtectionModeEnum);", out)

    def test_is_idempotent(self):
        first = self._run_hook("pub struct ProtectionModeExactMatch {\n}\n")
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (models / "protection_mode_exact_match.rs").write_bytes(first.encode("utf-8"))
        schemas = {
            "ProtectionModeEnum": {"type": "string", "enum": ["REDACT", "NONE"]},
            "ProtectionModeExactMatch": {"allOf": [{"$ref": "#/components/schemas/ProtectionModeEnum"}]},
        }
        ctx = Context(client_dir=tmp, spec={}, schemas=schemas)
        hook_17_scalar_allof_wrappers.run(ctx)
        self.assertEqual(
            (models / "protection_mode_exact_match.rs").read_text(encoding="utf-8"), first
        )


_CDT = "#/components/schemas/ClearableDateTime"
_CLEARABLE_DATE_TIME = {
    "description": "A date-time in RFC 3339 format, or an empty string to clear the persisted value.",
    "type": "string",
    "nullable": True,
    "anyOf": [
        {"type": "string", "format": "date-time", "nullable": True},
        {"type": "string", "maxLength": 0, "nullable": True},
    ],
    "x-clearable": True,
}

# The generator's raw (pre-`cargo fmt`) output for one clearable field and one other.
_UNFORMATTED_MODEL = (
    "use crate::models;\n"
    "use serde::{Deserialize, Serialize};\n\n"
    "#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]\n"
    "pub struct Changeset {\n"
    "    /// The due date of the task. Reset by providing an empty String.\n"
    '    #[serde(rename = "dueDate", default, with = "::serde_with::rust::double_option", '
    'skip_serializing_if = "Option::is_none")]\n'
    "    pub due_date: Option<Option<chrono::DateTime<chrono::FixedOffset>>>,\n"
    "    /// The priority of the task.\n"
    '    #[serde(rename = "priority", default, with = "::serde_with::rust::double_option", '
    'skip_serializing_if = "Option::is_none")]\n'
    "    pub priority: Option<Option<i32>>,\n"
    "}\n"
)


class ClearableDateTimeHookTest(unittest.TestCase):
    """`hook_19` (+ `scripts/preprocess.py`) keeps clearable date-times typed as chrono dates
    and sends a clear as `""`.

    Detection must cover both spec shapes: the `x-clearable` schema (camunda/camunda#68710,
    reached through `$ref`, a single-element `allOf`, or a chain of aliases) and the older
    nullable `date-time` with an "empty String" note. Missing either silently leaves a
    field that cannot be cleared, or — for `x-clearable` — an empty `ClearableDateTime`
    struct that cannot hold a date at all.
    """

    def _schemas(self) -> dict:
        return {
            "ClearableDateTime": dict(_CLEARABLE_DATE_TIME),
            "DueDateAlias": {"allOf": [{"$ref": _CDT}]},
            "Changeset": {
                "type": "object",
                "properties": {
                    "dueDate": {"allOf": [{"$ref": _CDT}], "description": "The due date."},
                    "followUpDate": {"$ref": _CDT},
                    "aliased": {"$ref": "#/components/schemas/DueDateAlias"},
                    "notAnAlias": {"allOf": [{"$ref": _CDT}, {"description": "x"}]},
                    "plain": {"type": "string", "format": "date-time", "nullable": True},
                },
            },
            "OldCorrections": {
                "type": "object",
                "description": "* `assignee` - clear by providing an empty String\n"
                "* `dueDate` - clear by providing an empty String\n",
                "properties": {
                    "assignee": {"type": "string", "nullable": True},
                    "dueDate": {"type": "string", "format": "date-time", "nullable": True},
                },
            },
            "OldChangeset": {
                "type": "object",
                "properties": {
                    "followUpDate": {
                        "type": "string",
                        "format": "date-time",
                        "nullable": True,
                        "description": "The follow-up date. Reset by providing an empty String.",
                    },
                },
            },
        }

    def test_detects_both_spec_shapes(self):
        found = hook_19_clearable_date_time.clearable_date_fields(self._schemas())
        self.assertEqual(
            found,
            {
                "Changeset": ["aliased", "dueDate", "followUpDate"],
                "OldChangeset": ["followUpDate"],
                "OldCorrections": ["dueDate"],
            },
        )

    def test_an_x_clearable_that_is_not_a_date_time_fails(self):
        schemas = {
            "ClearableNumber": {"type": "integer", "nullable": True, "x-clearable": True},
            "Thing": {"properties": {"n": {"$ref": "#/components/schemas/ClearableNumber"}}},
        }
        with self.assertRaises(SystemExit):
            hook_19_clearable_date_time.clearable_date_fields(schemas)

    def test_prepare_spec_rewrites_clearable_refs_and_drops_the_schema(self):
        spec = {"components": {"schemas": self._schemas()}}
        spec["components"]["schemas"]["Changeset"]["properties"].pop("notAnAlias")
        before = repr(spec)
        out, fields = hook_19_clearable_date_time.prepare_spec(spec)
        self.assertEqual(repr(spec), before, "the input spec must not be mutated")
        schemas = out["components"]["schemas"]
        self.assertNotIn("ClearableDateTime", schemas)
        props = schemas["Changeset"]["properties"]
        self.assertEqual(
            props["dueDate"],
            {
                "description": "The due date.",
                "type": "string",
                "format": "date-time",
                "nullable": True,
                "x-clearable": True,
            },
        )
        # No own description: the clearable schema's is carried over.
        self.assertTrue(props["followUpDate"]["description"].startswith("A date-time"))
        self.assertEqual(props["aliased"]["format"], "date-time")
        self.assertNotIn("$ref", repr(props))
        # The rewritten spec is still detected (x-clearable stays on the property), so the
        # post-processor may read either spec.
        self.assertEqual(hook_19_clearable_date_time.clearable_date_fields(schemas), fields)

    def test_prepare_spec_fails_if_a_clearable_schema_stays_referenced(self):
        spec = {"components": {"schemas": self._schemas()}}
        # `notAnAlias` is a two-element allOf: not rewritten, so it would generate an
        # empty ClearableDateTime struct.
        with self.assertRaises(SystemExit):
            hook_19_clearable_date_time.prepare_spec(spec)

    def _run_hook(self, model_text: str, extra_files: dict | None = None) -> Path:
        tmp = Path(tempfile.mkdtemp())
        models = tmp / "src" / "models"
        models.mkdir(parents=True)
        (tmp / "src" / "lib.rs").write_text("pub mod apis;\npub mod models;\n", encoding="utf-8")
        (models / "changeset.rs").write_bytes(model_text.encode("utf-8"))
        for name, body in (extra_files or {}).items():
            (models / name).write_text(body, encoding="utf-8")
        schemas = {
            "ClearableDateTime": dict(_CLEARABLE_DATE_TIME),
            "Changeset": {"properties": {"dueDate": {"allOf": [{"$ref": _CDT}]}}},
        }
        hook_19_clearable_date_time.run(Context(client_dir=tmp, spec={}, schemas=schemas))
        return tmp

    def test_patches_unformatted_generator_output(self):
        tmp = self._run_hook(_UNFORMATTED_MODEL)
        out = (tmp / "src" / "models" / "changeset.rs").read_text(encoding="utf-8")
        self.assertIn('rename = "dueDate", default, with = "crate::clearable::date_time"', out)
        # Only the clearable field: `priority` keeps double_option.
        self.assertEqual(out.count("::serde_with::rust::double_option"), 1)
        self.assertIn("pub due_date: Option<Option<chrono::DateTime<chrono::FixedOffset>>>,", out)
        self.assertIn("pub fn clear_due_date(&mut self) {", out)
        self.assertIn("self.due_date = Some(None);", out)
        self.assertIn("pub fn is_due_date_cleared(&self) -> bool {", out)
        self.assertNotIn("clear_priority", out)
        lib = (tmp / "src" / "lib.rs").read_text(encoding="utf-8")
        self.assertIn("pub mod models;\npub mod clearable;\n", lib)
        module = (tmp / "src" / "clearable.rs").read_text(encoding="utf-8")
        self.assertIn("pub mod date_time {", module)
        self.assertIn('Some(None) => serializer.serialize_str("")', module)

    def test_is_idempotent(self):
        tmp = self._run_hook(_UNFORMATTED_MODEL)
        once = (tmp / "src" / "models" / "changeset.rs").read_text(encoding="utf-8")
        lib_once = (tmp / "src" / "lib.rs").read_text(encoding="utf-8")
        schemas = {
            "ClearableDateTime": dict(_CLEARABLE_DATE_TIME),
            "Changeset": {"properties": {"dueDate": {"allOf": [{"$ref": _CDT}]}}},
        }
        hook_19_clearable_date_time.run(Context(client_dir=tmp, spec={}, schemas=schemas))
        self.assertEqual((tmp / "src" / "models" / "changeset.rs").read_text(encoding="utf-8"), once)
        self.assertEqual((tmp / "src" / "lib.rs").read_text(encoding="utf-8"), lib_once)

    def test_an_unexpected_field_shape_fails(self):
        # What the generator emits when fed the raw x-clearable spec.
        broken = _UNFORMATTED_MODEL.replace(
            'with = "::serde_with::rust::double_option", skip_serializing_if = "Option::is_none")]\n'
            "    pub due_date: Option<Option<chrono::DateTime<chrono::FixedOffset>>>,",
            'skip_serializing_if = "Option::is_none")]\n'
            "    pub due_date: Option<Box<models::ClearableDateTime>>,",
        )
        self.assertNotEqual(broken, _UNFORMATTED_MODEL)
        with self.assertRaises(SystemExit):
            self._run_hook(broken)

    def test_a_generated_clearable_date_time_struct_fails(self):
        with self.assertRaises(SystemExit):
            self._run_hook(
                _UNFORMATTED_MODEL,
                {"clearable_date_time.rs": "pub struct ClearableDateTime {\n}\n"},
            )


class EveryClearableDateIsPatchedTest(unittest.TestCase):
    """Class-scoped guard over the *real* bundle and generated client: every field the spec
    marks clearable is generated as a chrono date with the clearable serde, and no empty
    `ClearableDateTime` model exists."""

    _SPEC = _REPO_ROOT / "external-spec" / "bundled" / "rest-api.bundle.json"

    def test_every_clearable_field_uses_the_clearable_serde(self):
        if not _MODELS_DIR.exists() or not self._SPEC.exists():
            self.skipTest("generated client models or bundled spec are not present")
        spec = json.loads(self._SPEC.read_text(encoding="utf-8"))
        prepared, fields = hook_19_clearable_date_time.prepare_spec(spec)
        self.assertTrue(fields, "expected the spec to mark at least one clearable date-time")
        self.assertFalse(
            [n for n, s in prepared["components"]["schemas"].items() if s.get("x-clearable")]
        )
        offenders = []
        for model, wires in sorted(fields.items()):
            path = _MODELS_DIR / f"{snake_case(model)}.rs"
            text = path.read_text(encoding="utf-8")
            for wire in wires:
                pattern = hook_19_clearable_date_time._field_re(
                    wire, hook_19_clearable_date_time.CLEARABLE_WITH
                )
                if not pattern.search(text):
                    offenders.append(f"{path.name}: {wire}")
        self.assertEqual(offenders, [])
        for path in _MODELS_DIR.glob("*.rs"):
            self.assertNotRegex(path.read_text(encoding="utf-8"), r"pub struct ClearableDateTime\b")


class TenantIdsInjectionHookTest(unittest.TestCase):
    """`hook_07` emits default-tenant injection for operations whose body carries an optional
    `tenantIds` list (`optionalTenantIdsInBody`). `activateProbes` was the first such operation
    without a curated wrapper, and the runtime guard only failed once it appeared; these tests
    execute the hook so the selection and its failure modes are pinned directly."""

    @staticmethod
    def _op(op_id: str, *, ids: bool = True, tenant_id: bool = False, path: str = "/x") -> dict:
        return {
            "operationId": op_id,
            "path": path,
            "method": "post",
            "optionalTenantIdsInBody": ids,
            "optionalTenantIdInBody": tenant_id,
            "optionalTenantIdInBodyVariants": [],
        }

    @staticmethod
    def _spec(path: str = "/x", schema: str = "Req", body: bool = True) -> dict:
        op: dict = {}
        if body:
            op["requestBody"] = {
                "content": {"application/json": {"schema": {"$ref": f"#/components/schemas/{schema}"}}}
            }
        return {"paths": {path: {"post": op}}, "components": {"schemas": {schema: {}}}}

    def test_selects_a_new_operation_and_leaves_a_curated_one_alone(self):
        spec = self._spec()
        metadata = {
            "operations": [self._op("activateProbes"), self._op("activateJobs"), self._op("other", ids=False)]
        }
        self.assertEqual(
            hook_07_sdk_facade.build_tenant_ids_injection_map(spec, metadata),
            {"activate_probes": {"schema": "Req"}},
        )

    def test_raises_when_the_metadata_predates_the_flag(self):
        op = self._op("activateProbes")
        del op["optionalTenantIdsInBody"]
        with self.assertRaisesRegex(SystemExit, "optionalTenantIdsInBody"):
            hook_07_sdk_facade.build_tenant_ids_injection_map(self._spec(), {"operations": [op]})

    def test_raises_when_the_body_also_carries_a_singular_tenant_id(self):
        metadata = {"operations": [self._op("activateProbes", tenant_id=True)]}
        with self.assertRaisesRegex(SystemExit, "both tenantId and tenantIds"):
            hook_07_sdk_facade.build_tenant_ids_injection_map(self._spec(), metadata)

    def test_raises_when_the_operation_has_no_json_body(self):
        metadata = {"operations": [self._op("activateProbes")]}
        with self.assertRaisesRegex(SystemExit, "no JSON body"):
            hook_07_sdk_facade.build_tenant_ids_injection_map(self._spec(body=False), metadata)

    _OP = {
        "module": "probe_api",
        "fn": "activate_probes",
        "params": "ActivateProbesParams",
    }
    _MODEL = "pub tenant_ids: Option<Vec<models::TenantId>>,\n pub tenant_filter: Option<models::TenantFilterEnum>,"

    def _render(self, body_field: str, model: str | None = None) -> str:
        op = dict(self._OP, text="pub struct ActivateProbesParams {\n    " + body_field + ",\n}")
        return hook_07_sdk_facade._render_tenant_ids_injector(op, {"schema": "Req"}, model or self._MODEL)

    def test_renders_the_injector_for_a_required_body(self):
        out = self._render("pub req: models::Req")
        self.assertIn("pub(crate) fn inject_default_tenant_ids_activate_probes(", out)
        self.assertIn(
            "apply_default_tenant_ids(params.req.tenant_filter, &mut params.req.tenant_ids, config);", out
        )

    def test_renders_the_injector_for_an_optional_body(self):
        out = self._render("pub req: Option<models::Req>")
        self.assertIn("if let Some(b) = params.req.as_mut() {", out)
        self.assertIn("apply_default_tenant_ids(b.tenant_filter, &mut b.tenant_ids, config);", out)

    def test_raises_when_the_model_lacks_a_field_the_helper_needs(self):
        for missing in ("tenant_ids", "tenant_filter"):
            model = "\n".join(l for l in self._MODEL.splitlines() if missing not in l)
            with self.assertRaisesRegex(SystemExit, missing):
                self._render("pub req: models::Req", model)


class MultiValueDiscriminatorsTest(unittest.TestCase):
    """hook_21: every discriminator value mapped to a shared member gets its own variant."""

    _ENUM = (
        "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]\n"
        '#[serde(tag = "op")]\n'
        "pub enum Op {\n"
        '    #[serde(rename = "aOne")]\n'
        "    AOne(Box<models::Shared>),\n"
        '    #[serde(rename = "Other")]\n'
        "    Other(Box<models::OtherOp>),\n"
        "}\n"
        "\n"
        "impl Default for Op {\n"
        "    fn default() -> Self {\n"
        "        Self::AOne(Default::default())\n"
        "    }\n"
        "}\n"
    )
    _SCHEMAS = {
        "Op": {
            "oneOf": [{"$ref": "#/components/schemas/Shared"}, {"$ref": "#/components/schemas/OtherOp"}],
            "discriminator": {
                "propertyName": "op",
                "mapping": {
                    "aOne": "#/components/schemas/Shared",
                    "Other": "#/components/schemas/OtherOp",
                    "a-two": "#/components/schemas/Shared",
                    "AThree": "#/components/schemas/Shared",
                },
            },
        },
        "Single": {
            "oneOf": [{"$ref": "#/components/schemas/OtherOp"}],
            "discriminator": {"propertyName": "op", "mapping": {"x": "#/components/schemas/OtherOp"}},
        },
    }

    def _run(self, enum_text: str) -> str:
        models, ctx = _make_models({"op.rs": enum_text})
        ctx.schemas = self._SCHEMAS
        hook_21_multi_value_discriminators.run(ctx)
        return (models / "op.rs").read_text(encoding="utf-8")

    def test_adds_a_variant_per_shared_value_after_the_generated_one(self):
        out = self._run(self._ENUM)
        self.assertIn(
            '    #[serde(rename = "aOne")]\n'
            "    AOne(Box<models::Shared>),\n"
            '    #[serde(rename = "a-two")]\n'
            "    ATwo(Box<models::Shared>),\n"
            '    #[serde(rename = "AThree")]\n'
            "    AThree(Box<models::Shared>),\n"
            '    #[serde(rename = "Other")]\n',
            out,
        )
        self.assertIn("Self::AOne(Default::default())", out)

    def test_is_idempotent(self):
        once = self._run(self._ENUM)
        self.assertEqual(self._run(once), once)

    def test_only_selects_schemas_with_a_shared_member(self):
        self.assertEqual(
            list(hook_21_multi_value_discriminators.multi_value_mappings(self._SCHEMAS)), ["Op"]
        )

    def test_an_empty_value_is_added_once(self):
        schemas = json.loads(json.dumps(self._SCHEMAS))
        schemas["Op"]["discriminator"]["mapping"][""] = "#/components/schemas/Shared"
        models, ctx = _make_models({"op.rs": self._ENUM})
        ctx.schemas = schemas
        hook_21_multi_value_discriminators.run(ctx)
        once = (models / "op.rs").read_text(encoding="utf-8")
        hook_21_multi_value_discriminators.run(ctx)
        twice = (models / "op.rs").read_text(encoding="utf-8")
        self.assertEqual(twice, once)
        self.assertEqual(once.count('#[serde(rename = "")]'), 1)
        self.assertIn("    Variant(Box<models::Shared>),\n", once)

    def test_rejects_values_that_need_escaping_in_a_rust_literal(self):
        for value in ('phase"two', "phase\\two"):
            schemas = json.loads(json.dumps(self._SCHEMAS))
            schemas["Op"]["discriminator"]["mapping"][value] = "#/components/schemas/Shared"
            models, ctx = _make_models({"op.rs": self._ENUM})
            ctx.schemas = schemas
            with self.subTest(value=value), self.assertRaisesRegex(RuntimeError, "quote or backslash"):
                hook_21_multi_value_discriminators.run(ctx)

    def test_fails_when_no_variant_wraps_the_shared_member(self):
        with self.assertRaisesRegex(RuntimeError, "no variant wrapping Shared"):
            self._run(self._ENUM.replace("models::Shared", "models::Renamed"))


class EveryMappedDiscriminatorHasAVariantTest(unittest.TestCase):
    """Guard over the real generated client: every value in every `oneOf` discriminator
    mapping of the bundled spec is a `#[serde(rename = ...)]` variant of its enum."""

    def test_every_mapped_value_has_a_variant(self):
        spec_path = _REPO_ROOT / "external-spec" / "bundled" / "rest-api.bundle.json"
        if not _MODELS_DIR.exists() or not spec_path.exists():
            self.skipTest("generated client or bundled spec is not present")
        schemas = json.loads(spec_path.read_text(encoding="utf-8"))["components"]["schemas"]
        missing = []
        for name, schema in schemas.items():
            disc = (schema.get("discriminator") or {}) if isinstance(schema, dict) else {}
            if "oneOf" not in schema or not disc.get("mapping"):
                continue
            path = _MODELS_DIR / f"{snake_case(name)}.rs"
            # A single-member `oneOf` is collapsed into its member, with no union enum.
            if not path.exists() or not _TAG_RE.search(path.read_text(encoding="utf-8")):
                continue
            text = path.read_text(encoding="utf-8")
            for value in disc["mapping"]:
                if f'#[serde(rename = "{value}")]' not in text:
                    missing.append(f"{name}: {value}")
        self.assertEqual(missing, [])



class DefaultedDiscriminatorsTest(unittest.TestCase):
    """hook_22: a union whose tag is optional on one member decodes a value without it."""

    _ENUM = (
        "use crate::models;\n"
        "use serde::{Deserialize, Serialize};\n\n"
        "#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]\n"
        '#[serde(tag = "type")]\n'
        "pub enum Instr {\n"
        '    #[serde(rename = "TERMINATE")]\n'
        "    Terminate(Box<models::Term>),\n"
        '    #[serde(rename = "STUB")]\n'
        "    Stub(Box<models::Stub>),\n"
        "}\n"
        "\n"
        "impl Default for Instr {\n"
        "    fn default() -> Self {\n"
        "        Self::Terminate(Default::default())\n"
        "    }\n"
        "}\n"
    )

    @staticmethod
    def _schemas(term_required=("afterElementId",), stub_required=("ids", "type")) -> dict:
        return {
            "Instr": {
                "oneOf": [{"$ref": "#/components/schemas/Term"}, {"$ref": "#/components/schemas/Stub"}],
                "discriminator": {
                    "propertyName": "type",
                    "mapping": {"TERMINATE": "#/components/schemas/Term", "STUB": "#/components/schemas/Stub"},
                },
            },
            "Term": {"required": list(term_required), "properties": {"type": {}, "afterElementId": {}}},
            "Stub": {"required": list(stub_required), "properties": {"type": {}, "ids": {}}},
            # One member: the generator collapses it to the member's struct.
            "Single": {
                "oneOf": [{"$ref": "#/components/schemas/Term"}],
                "discriminator": {"propertyName": "type", "mapping": {"TERMINATE": "#/components/schemas/Term"}},
            },
        }

    def _run(self, enum_text: str, schemas: dict) -> str:
        models, ctx = _make_models({"instr.rs": enum_text})
        ctx.schemas = schemas
        hook_22_defaulted_discriminators.run(ctx)
        return (models / "instr.rs").read_text(encoding="utf-8")

    def test_finds_the_member_whose_tag_is_optional(self):
        self.assertEqual(
            hook_22_defaulted_discriminators.defaulted_unions(self._schemas()), {"Instr": ("type", "TERMINATE")}
        )
        # Through allOf too.
        schemas = self._schemas(term_required=())
        schemas["Term"]["allOf"] = [{"required": ["type"]}]
        self.assertEqual(hook_22_defaulted_discriminators.defaulted_unions(schemas), {})

    def test_leaves_a_union_with_several_optional_tags_alone(self):
        schemas = self._schemas(stub_required=("ids",))
        self.assertEqual(hook_22_defaulted_discriminators.defaulted_unions(schemas), {})

    def test_supplies_the_default_tag_and_keeps_the_tagged_serialize(self):
        out = self._run(self._ENUM, self._schemas())
        self.assertIn("#[derive(Clone, Debug, PartialEq, Serialize)]\n#[serde(tag = \"type\")]\npub enum Instr {", out)
        self.assertIn("impl<'de> Deserialize<'de> for Instr {", out)
        self.assertIn('map.insert("type".to_owned(), serde_json::Value::String("TERMINATE".to_owned()));', out)
        self.assertIn('            #[serde(rename = "STUB")]\n            Stub(Box<models::Stub>),\n', out)
        self.assertIn("            Tagged::Stub(v) => Self::Stub(v),\n", out)
        self.assertIn("Self::Terminate(Default::default())", out)

    def test_is_idempotent(self):
        once = self._run(self._ENUM, self._schemas())
        self.assertEqual(self._run(once, self._schemas()), once)

    def test_fails_when_the_enum_is_not_in_the_expected_shape(self):
        with self.assertRaises(RuntimeError):
            self._run(self._ENUM.replace('tag = "type"', 'tag = "kind"'), self._schemas())
        with self.assertRaises(RuntimeError):
            self._run(self._ENUM.replace('"TERMINATE"', '"OTHER"'), self._schemas())



class DocsUniqueItemsVecTest(unittest.TestCase):
    def test_rewrites_hashset_in_docs_idempotently(self):
        from scripts.hooks import hook_23_docs_unique_items_vec as hook

        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            (tmp / "docs").mkdir()
            (tmp / "src" / "models").mkdir(parents=True)
            (tmp / "src" / "models" / "m.rs").write_text("pub tags: Option<Vec<String>>,\n")
            doc = tmp / "docs" / "M.md"
            doc.write_text("**tags** | Option<**HashSet<String>**> | x | [optional]\n")
            ctx = Context(client_dir=tmp, spec={}, schemas={})
            hook.run(ctx)
            hook.run(ctx)
            self.assertEqual(
                doc.read_text(), "**tags** | Option<**Vec<String>**> | x | [optional]\n"
            )

    def test_fails_if_model_uses_hashset(self):
        from scripts.hooks import hook_23_docs_unique_items_vec as hook

        with tempfile.TemporaryDirectory() as d:
            tmp = Path(d)
            (tmp / "src" / "models").mkdir(parents=True)
            (tmp / "src" / "models" / "m.rs").write_text("pub tags: HashSet<String>,\n")
            with self.assertRaises(RuntimeError):
                hook.run(Context(client_dir=tmp, spec={}, schemas={}))


if __name__ == "__main__":
    unittest.main()
