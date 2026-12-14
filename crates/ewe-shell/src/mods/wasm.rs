//! Web 端单文件 TSX 编译（WASM），供浏览器内即时编辑/运行 Mod。

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn compile_single_tsx(filename: &str, source: &str) -> Result<String, JsValue> {
    nsh_bundler::compile_module(filename, source)
        .map_err(|e| JsValue::from_str(&e.to_string()))
}
