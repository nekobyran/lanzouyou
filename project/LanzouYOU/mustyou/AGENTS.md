# RustUI 应用约定

先用 `rustui component search QUERY --json` 查询组件，再以 `rustui component describe NAME --json` 读取属性和事件。使用稳定的组件键和类型化属性。业务状态由应用持有。

`rustui dev --ir ui.json --output preview` 跟踪 UI IR。每次渲染同时写入 `frame.png` 与 `tree.json`。通过 `rustui inspect --node KEY --ir ui.json --json` 查看节点，或在同一 `rustui mcp` 会话中操作后预览。Rust 代码改动后重新构建。
