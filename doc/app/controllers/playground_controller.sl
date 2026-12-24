# Playground controller — interactive client-side WebAssembly demo.

class PlaygroundController < Controller
  # GET /playground
  def index
    render(
      "playground/index",
      {
        "title": "WASM Playground — SoliDB",
        "description": "Run real SoliDB (SDBQL, SQL, documents, aggregations) 100% in your browser via WebAssembly.",
        "article": nil,
        "layout": "blog"
      }
    )
  end
end
