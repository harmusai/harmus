# http-get example plugin

A small plugin that fetches an http(s) URL. It demonstrates the v0.7.0
permission model:

```ts
permissions: { filesystem: "none", shell: false, network: true }
```

`ctx.fetch` is the supported network API. It throws unless `network: true`,
and `harmus plugins validate` rejects a plugin that imports a network module
or calls the global `fetch` without declaring the permission. The plugin does
not receive filesystem access at all.

Install it by copying this directory to `.harmus/plugins/http-get`, then:

```sh
harmus plugins validate http-get
harmus plugins info http-get
harmus ask "use http_get to read https://example.com and summarize it"
```

The body is capped at 20,000 characters so a large response cannot flood the
model context.
