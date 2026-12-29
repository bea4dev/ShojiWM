//! Tells which textures a stage shader reads only at the pixel it is drawing.
//!
//! A change in such a texture changes the output only where it is. And when it is `tex`, the
//! shader gets the same colors from a smaller `tex` as from one that was scaled up
//! first: either way it sees one bilinear sample at the pixel's own position. The scale-up can
//! then be skipped. This looks at the source text, so it only says yes to what it fully
//! recognizes; anything else, however harmless, is a no and costs nothing but the shortcut.

use std::collections::HashSet;

/// The stage's input `tex` and the textures `source` declares, as far as every read of them is
/// literally `texture2D(name, effect.texture_uv)` with the coordinates ShojiWM passed in.
pub(crate) fn textures_read_in_place(source: &str) -> HashSet<String> {
    let Some(tokens) = tokenize(source) else {
        return HashSet::new();
    };
    let declared = tokens
        .windows(4)
        .filter(|window| window[..2] == ["uniform", "sampler2D"] && window[3] == ";")
        .map(|window| window[2]);
    std::iter::once("tex")
        .chain(declared)
        .filter(|name| reads_in_place(&tokens, name))
        .map(str::to_owned)
        .collect()
}

fn reads_in_place(tokens: &[&str], texture: &str) -> bool {
    let token = |index: Option<usize>| index.and_then(|i| tokens.get(i)).copied().unwrap_or("");
    let before = |index: usize, distance: usize| token(index.checked_sub(distance));
    let after = |index: usize, distance: usize| token(index.checked_add(distance));

    for (index, current) in tokens.iter().enumerate() {
        let recognized = match *current {
            // Could redefine any of the names below.
            "#" => false,
            // Could hand a changed context to a helper that reads in place.
            "out" | "inout" | "make_effect_context" => false,
            // `texture2D` must be the built-in.
            "texture2D" => after(index, 1) == "(" && after(index, 2) != "sampler2D",
            name if name == texture => {
                let read = [before(index, 2), before(index, 1)] == ["texture2D", "("]
                    && (1..=5).map(|distance| after(index, distance)).eq([
                        ",",
                        "effect",
                        ".",
                        "texture_uv",
                        ")",
                    ]);
                let declaration = [before(index, 2), before(index, 1), after(index, 1)]
                    == ["uniform", "sampler2D", ";"];
                read || declaration
            }
            // Contexts are only ever parameters named `effect`: no copies, no new ones.
            "EffectContext" => {
                matches!(before(index, 1), "(" | "," | "in" | "const")
                    && after(index, 1) == "effect"
                    && matches!(after(index, 2), "," | ")")
            }
            "effect" => {
                // `++effect.texture_uv.x`
                !matches!(before(index, 1), "++" | "--")
                    && match after(index, 1) {
                        "." => !writes(&tokens[index + 2..]),
                        "," | ")" => true,
                        _ => false,
                    }
            }
            "texture_uv" => [before(index, 2), before(index, 1)] == ["effect", "."],
            _ => true,
        };
        if !recognized {
            return false;
        }
    }
    true
}

/// Whether the field path at the start of `tokens` (`texture_uv.x`, ...) is assigned to.
fn writes(tokens: &[&str]) -> bool {
    let mut rest = tokens.get(1..).unwrap_or_default();
    while let [".", _, tail @ ..] = rest {
        rest = tail;
    }
    matches!(
        rest.first(),
        // An index may be anything, so do not look past it.
        Some(&("[" | "=" | "+=" | "-=" | "*=" | "/=" | "++" | "--"))
    )
}

/// Identifiers, numbers and operators without comments. `None` for text GLSL does not allow.
fn tokenize(source: &str) -> Option<Vec<&str>> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &source[index..];
        let length = if rest.starts_with("//") {
            let length = rest.find('\n').unwrap_or(rest.len());
            // A continued comment line; not worth following.
            if rest[..length].trim_end().ends_with('\\') {
                return None;
            }
            index += length;
            continue;
        } else if rest.starts_with("/*") {
            index += rest[2..].find("*/")? + 4;
            continue;
        } else if !bytes[index].is_ascii() || bytes[index] == b'\\' {
            return None;
        } else if bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        } else if bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_' {
            rest.bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                .count()
        } else if ["++", "--", "+=", "-=", "*=", "/=", "=="]
            .iter()
            .any(|operator| rest.starts_with(operator))
        {
            2
        } else {
            1
        };
        tokens.push(&rest[..length]);
        index += length;
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::textures_read_in_place;

    fn reads_input_in_place(source: &str) -> bool {
        textures_read_in_place(source).contains("tex")
    }

    fn stage(body: &str) -> String {
        format!("vec4 shader_main(EffectContext effect) {{\n{body}\n}}\n")
    }

    #[test]
    fn plain_reads_are_recognized() {
        for body in [
            "return texture2D(tex, effect.texture_uv);",
            "return texture2D( tex ,\n  effect . texture_uv ) * 0.5;",
            "vec4 c = texture2D(tex, effect.texture_uv); // tex is blurred\nreturn c;",
            "/* tex, #define */ return texture2D(tex, effect.texture_uv).bgra;",
            // Other textures and other uses of the coordinates are free.
            "return texture2D(tex, effect.texture_uv) * texture2D(mask, effect.texture_uv * 0.5).a;",
            "if (effect.texture_uv.x == 0.5) { return vec4(0.0); }\nreturn texture2D(tex, effect.texture_uv);",
            "return texture2D(tex, effect.texture_uv) * effect_frame_coverage(effect);",
            // Does not read it at all.
            "return vec4(effect.texture_uv, 0.0, 1.0);",
        ] {
            assert!(reads_input_in_place(&stage(body)), "{body}");
        }
        let helper = "vec4 input_color(const in EffectContext effect, float k) {\n\
             return texture2D(tex, effect.texture_uv) * k;\n}\n";
        assert!(reads_input_in_place(&format!(
            "uniform sampler2D mask;\n{helper}{}",
            stage("return input_color(effect, 0.5);")
        )));
    }

    #[test]
    fn anything_else_is_not() {
        for body in [
            // Elsewhere, or in another way.
            "return texture2D(tex, effect.texture_uv + vec2(0.01));",
            "return texture2D(tex, effect.texture_uv.yx);",
            "return texture2D(tex, effect_content_uv(effect));",
            "return texture2D(tex, effect.texture_uv, 1.0);",
            "return texture2DLodEXT(tex, effect.texture_uv, 1.0);",
            "vec2 uv = effect.texture_uv; return texture2D(tex, uv);",
            "return blur(tex, effect);",
            // Changed coordinates.
            "effect.texture_uv += 0.1; return texture2D(tex, effect.texture_uv);",
            "effect.texture_uv.x = 0.1; return texture2D(tex, effect.texture_uv);",
            "effect.texture_uv[0] = 0.1; return texture2D(tex, effect.texture_uv);",
            "effect.texture_uv.x++; return texture2D(tex, effect.texture_uv);",
            "--effect.texture_uv.x; return texture2D(tex, effect.texture_uv);",
            "effect = other(); return texture2D(tex, effect.texture_uv);",
            "EffectContext effect = other(); return texture2D(tex, effect.texture_uv);",
            "EffectContext moved = effect; moved.texture_uv.x = 0.0; return read(moved);",
            "EffectContext moved = effect; return texture2D(tex, moved.texture_uv);",
            "return read(make_effect_context(vec2(0.0), vec2(1.0), vec4(0.0), vec4(0.0)));",
            // A continued comment hides the next line from GLSL.
            "// \\\nreturn vec4(0.0);\nreturn texture2D(tex, effect.texture_uv);",
        ] {
            assert!(!reads_input_in_place(&stage(body)), "{body}");
        }
        let in_place = stage("return texture2D(tex, effect.texture_uv);");
        for prefix in [
            "#define texture_uv frame_uv\n",
            "#define READ(p) texture2D(tex, p)\n",
            "#extension GL_OES_standard_derivatives : enable\n",
            "void move(inout EffectContext effect) { effect.texture_uv.x = 0.0; }\n",
            "vec4 texture2D(sampler2D t, vec2 uv) { return vec4(0.0); }\n",
            "vec4 read(EffectContext moved) { return texture2D(tex, moved.texture_uv); }\n",
            "// 日本語のコメントは読み飛ばす\nfloat 値;\n",
            "/* never closed\n",
        ] {
            assert!(
                !reads_input_in_place(&format!("{prefix}{in_place}")),
                "{prefix}"
            );
        }
        assert!(reads_input_in_place(&format!(
            "// 日本語のコメント\n{in_place}"
        )));
    }

    #[test]
    fn declared_textures_are_judged_one_by_one() {
        let shader = |mask_read: &str| {
            format!(
                "uniform sampler2D mask;\nuniform float k;\n{}",
                stage(&format!(
                    "float a = {mask_read}.a * k;\n\
                     return texture2D(tex, effect.texture_uv + vec2(a)) * a;"
                ))
            )
        };
        let names = |source: &str| {
            let mut names: Vec<_> = textures_read_in_place(source).into_iter().collect();
            names.sort();
            names
        };
        // Where `tex` is read does not matter for `mask`.
        assert_eq!(
            names(&shader("texture2D(mask, effect.texture_uv)")),
            ["mask"]
        );
        for elsewhere in [
            "texture2D(mask, effect.texture_uv * 0.5)",
            "texture2D(mask, effect_content_uv(effect))",
            "blur(mask, effect)",
        ] {
            assert!(names(&shader(elsewhere)).is_empty(), "{elsewhere}");
        }
        assert!(
            names(&format!(
                "#define mask other\n{}",
                shader("texture2D(mask, effect.texture_uv)")
            ))
            .is_empty()
        );
        // A helper that takes any texture under the same name.
        assert!(
            names(&format!(
                "vec4 read(sampler2D mask, vec2 uv) {{ return texture2D(mask, uv); }}\n{}",
                shader("texture2D(mask, effect.texture_uv)")
            ))
            .is_empty()
        );
    }

    /// The masks the default config draws blurs with, which this is for.
    #[test]
    fn the_default_config_qualifies() {
        for name in ["layer-blur-mask.frag", "backdrop-fade.frag"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../packages/config/src/effect")
                .join(name);
            let textures = textures_read_in_place(&std::fs::read_to_string(path).unwrap());
            assert!(textures.contains("tex"), "{name}");
            assert_eq!(
                textures.contains("layer_mask"),
                name == "layer-blur-mask.frag"
            );
        }
    }
}
