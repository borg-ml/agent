# Borg web search

Borg exposes one provider-neutral web_search tool. It works with no
configuration at all: with no provider credential present it searches through
routes that need none, and when credentials are present it prefers those
providers instead. The model-facing tool never accepts credentials as input; credentials
stay in the host environment. The tool returns bounded normalized results:

- backend: the concrete backend that answered, or `federated` when auto mode
  merged multiple providers;
- query and an optional backend request id;
- result title, source URL, bounded snippet, and optional publication date;
- contributing backends for federated responses;
- optional warnings.

The URL is the provenance boundary. Search snippets are discovery context, not
authoritative page contents, and Borg does not silently turn this tool into an
unbounded page-fetching runtime.

## Configuration

Search needs no configuration. With no key set, Borg tries three keyless routes
one after another until one answers:

1. `exa-mcp`, the public Exa MCP endpoint (https://mcp.exa.ai/mcp, a JSON-RPC
   tools/call of web_search_exa);
2. `firecrawl-mcp`, the public Firecrawl MCP endpoint
   (https://mcp.firecrawl.dev/v2/mcp, a tools/call of firecrawl_search);
3. `duckduckgo`, DuckDuckGo's HTML results page.

Credentials are optional and are preferred when present:

    EXA_API_KEY
    FIRECRAWL_API_KEY
    PARALLEL_API_KEY
    BRAVE_SEARCH_API_KEY
    TAVILY_API_KEY
    PERPLEXITY_API_KEY

Each name is also accepted with a BORG_ prefix. Select a backend with
BORG_SEARCH_BACKEND=auto|exa|firecrawl|parallel|brave|tavily|perplexity|exa-mcp|firecrawl-mcp|duckduckgo.

auto is the default and resolves in this order:

- with one or more credentials, it fans out to every configured keyed backend in
  stable order (Exa, Firecrawl, Parallel, Brave, Tavily, then Perplexity). Results are
  URL-deduplicated and capped at the requested count. A provider failure becomes
  a warning when another provider succeeds; if every provider fails, the tool
  returns an error.
- with no credentials at all, auto tries the keyless routes in the order above. A
  rate limit, a bot check or another retryable failure moves on to the next route
  and is reported as a warning.

Naming exa-mcp (aliases exa_mcp and keyless), firecrawl-mcp or duckduckgo starts
with that route even when credentials exist. Naming a keyed backend explicitly stays single-provider and
does not silently switch to another provider. If BORG_SEARCH_BACKEND names a
keyed backend with no credential, Borg omits the tool rather than advertising a
capability that cannot run.

## Switching provider at runtime

The backend can change without restarting Borg. Each search uses the first of
these that is set:

1. the per-call `backend` argument of web_search
   (any name BORG_SEARCH_BACKEND accepts);
2. the user setting `[search] backend` in `~/.config/borg/agent.toml`
   (`$XDG_CONFIG_HOME/borg/agent.toml`), read again on every call;
3. BORG_SEARCH_BACKEND in the host environment;
4. auto.

To change the default for every session, ask the agent to call
`update_agent_settings` with `{"search": {"backend": "brave"}}`, or edit the
file directly:

    [search]
    backend = "brave"

Set `"backend": "auto"` to return to automatic selection. The setting holds a
backend name only; it never holds credentials, and the tool never accepts or
echoes them.

Choosing a keyed backend per call or in the setting when its credential is not
configured fails with an error naming the missing variable (for example
BRAVE_SEARCH_API_KEY); Borg does not fall back to another provider.

When Exa's keyless route is rate limited, the endpoint answers with a normal
JSON-RPC result flagged `ai.exa/rateLimited`. Borg treats that as a failure, not
as zero results, and under auto moves on to the next keyless route. The error lists the keyed backends configured on
the host by name, so the agent can retry with `backend` set to one of them, or
it names the credential variables when none is configured.

Two consequences are worth knowing. Adding a credential replaces the keyless
routes under auto rather than supplementing them, so there is no automatic
fallback to a free route if a keyed provider errors or rate-limits. And the
keyless routes are public third-party services, so their rate limits and terms
apply to whatever traffic a deployment sends them.

BORG_SEARCH_TIMEOUT_SECS controls the request timeout and defaults to 20
seconds.

## Bounds and selection

The tool accepts a query of at most 400 characters, at most 20 results, and at
most 20 include/exclude domain filters. Snippets are capped at 2,000
characters per result and provider response bodies at 8 MiB. Domain filters are
also applied after normalization so the contract remains consistent across
backends.

The direct adapters follow the vendors' current API contracts:

- [Exa Search API](https://exa.ai/docs/reference/search) uses
  POST /search, the x-api-key header, numResults, and optional domain filters.
- [Firecrawl Search API](https://docs.firecrawl.dev/api-reference/endpoint/search)
  uses POST /v2/search, a bearer token, limit, web sources, and optional domain
  filters.
- [Parallel Search API](https://docs.parallel.ai/api-reference/search/search)
  uses POST /v1/search, the x-api-key header, an objective plus search query,
  and bounded total excerpt characters.
- [Brave Web Search API](https://api-dashboard.search.brave.com/api-reference/web/search/get)
  uses GET /res/v1/web/search, the X-Subscription-Token header, and a bounded
  result count.
- `exa-mcp` uses the public Exa MCP endpoint: POST /mcp, a JSON-RPC 2.0
  tools/call of web_search_exa with a query and a result count, answered as
  server-sent events. That endpoint has no domain-filter parameter, so
  include/exclude filters are applied after normalization like every other
  backend.

These adapters live in borg-search; the agent dispatcher receives only the
WebSearchProvider trait. Native and subscription-backed model lanes therefore
share the same tool and provenance semantics.
