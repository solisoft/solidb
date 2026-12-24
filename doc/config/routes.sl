# Routes configuration
# Define your application routes here

# Home page
get("/", "home#index")

# Health check endpoint
get("/health", "home#health")

# Documentation (migrated from the old www site)
get("/docs", "docs#index")

# The SDBQL reference, rendered from data/sdbql/ (sdbql_controller.sl).
# Before /docs/:page, which would otherwise take "sdbql" as a page.
get("/docs/sdbql", "sdbql#index")
get("/docs/sdbql/functions", "sdbql#functions")
get("/docs/sdbql/functions/:name", "sdbql#function")
get("/docs/sdbql/sample-data", "sdbql#sample_data")
get("/docs/sdbql/:page", "sdbql#page")

get("/docs/:page", "docs#show")

get("/blog", "blog#index")
# Before /blog/:slug, which would otherwise take "feed.xml" as a slug.
get("/blog/feed.xml", "blog#feed")
get("/blog/:slug", "blog#show")

# Interactive in-browser WebAssembly playground
get("/playground", "playground#index")

print("Routes loaded!")
