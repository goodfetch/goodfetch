//! The rewrite of model-typed dict defaults, as a function of the text
//! `datamodel-code-generator` writes.

use super::rewrite;

const MODELS: &str =
    "class Mode(RootModel[Plain | Deep]):\n    root: Plain | Deep\n\n\nclass Sample(BaseModel):\n";

/// A model-typed field's dict default, on one line or wrapped, plain or
/// `Annotated`, is constructed through a factory; a map's dict default, a
/// list default and a scalar one are left as written, and a file with none
/// is not rewritten.
#[test]
fn a_model_fields_dict_default_is_constructed_and_nothing_else_is() {
    let file = format!(
        "{MODELS}    mode: Annotated[Mode | None, Field(validate_default=True)] = {{\n        \"kind\": \"plain\"\n    }}\n    \"\"\"How.\"\"\"\n    other: Mode | None = {{\"kind\": \"deep\", \"depth\": 1}}\n    tags: dict[str, str] | None = {{\"kind\": \"sample\"}}\n    seen: list[Mode] | None = []\n    pages: int | None = 3\n"
    );

    assert_eq!(
        rewrite(&file),
        Some(format!(
            "{MODELS}    mode: Annotated[Mode | None, Field(validate_default=True)] = Field(default_factory=lambda: Mode.model_validate({{\n        \"kind\": \"plain\"\n    }}))\n    \"\"\"How.\"\"\"\n    other: Mode | None = Field(default_factory=lambda: Mode.model_validate({{\"kind\": \"deep\", \"depth\": 1}}))\n    tags: dict[str, str] | None = {{\"kind\": \"sample\"}}\n    seen: list[Mode] | None = []\n    pages: int | None = 3\n"
        ))
    );
    assert_eq!(
        rewrite(&format!("{MODELS}    pages: int | None = 3\n")),
        None
    );
}

/// A type the file does not define as a model, though written like one,
/// keeps its dict.
#[test]
fn a_type_the_file_does_not_define_keeps_its_dict() {
    let file = format!("{MODELS}    other: Elsewhere | None = {{\"kind\": \"plain\"}}\n");

    assert_eq!(rewrite(&file), None);
}

/// Experimental `RootModel` classes gain a class docstring carrying the
/// Experimental marker (whether `root`'s docstring is single-line or
/// multi-line), while stable `RootModel` classes stay unmarked.
#[test]
fn experimental_root_models_gain_a_class_docstring() {
    let exp = crate::codegen::EXPERIMENTAL;
    let file = format!(
        "\
class StableId(RootModel[str]):
    root: str
    \"\"\"A stable ID.\"\"\"


class ExpSingle(RootModel[int]):
    root: int
    \"\"\"{exp}\"\"\"


class ExpMulti(RootModel[int]):
    root: int
    \"\"\"
    A count.

    {exp}
    \"\"\"
"
    );

    let rewritten = rewrite(&file).expect("experimental RootModels must be rewritten");
    assert!(
        !rewritten.contains(&format!(
            "class StableId(RootModel[str]):\n    \"\"\"{exp}\"\"\""
        )),
        "{rewritten}"
    );
    assert!(
        rewritten.contains(&format!(
            "class ExpSingle(RootModel[int]):\n    \"\"\"{exp}\"\"\"\n\n    root: int"
        )),
        "{rewritten}"
    );
    assert!(
        rewritten.contains(&format!(
            "class ExpMulti(RootModel[int]):\n    \"\"\"{exp}\"\"\"\n\n    root: int"
        )),
        "{rewritten}"
    );
}

/// A `TypeAliasType` helper alias referenced only by Experimental classes gets
/// an attribute docstring carrying the Experimental marker; one referenced by
/// a stable class stays unmarked.
#[test]
fn experimental_only_type_aliases_gain_an_attribute_docstring() {
    let exp = crate::codegen::EXPERIMENTAL;
    let file = format!(
        "\
ExpProp = TypeAliasType(
    \"ExpProp\", Annotated[int, Field(ge=0)]
)


StableProp = TypeAliasType(
    \"StableProp\", Annotated[int, Field(ge=0)]
)


class ExpModel(BaseModel):
    \"\"\"An experimental model.

    {exp}
    \"\"\"

    counts: dict[str, ExpProp] | None = None
    shared: dict[str, StableProp] | None = None


class StableModel(BaseModel):
    \"\"\"A stable model.\"\"\"

    shared: dict[str, StableProp] | None = None
"
    );

    let rewritten = rewrite(&file).expect("experimental-only TypeAliasType must be rewritten");
    assert!(
        rewritten.contains(&format!(
            "ExpProp = TypeAliasType(\n    \"ExpProp\", Annotated[int, Field(ge=0)]\n)\n\"\"\"{exp}\"\"\"\n"
        )),
        "{rewritten}"
    );
    assert!(
        !rewritten.contains(&format!(
            "StableProp = TypeAliasType(\n    \"StableProp\", Annotated[int, Field(ge=0)]\n)\n\"\"\"{exp}\"\"\""
        )),
        "{rewritten}"
    );
}
