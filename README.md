# json-server-rs

[![CI](https://github.com/kr1shhna/json-server-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/kr1shhna/json-server-rs/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/kr1shhna/json-server-rs)](https://github.com/kr1shhna/json-server-rs/releases) [![crates.io](https://img.shields.io/crates/v/json-server-rs)](https://crates.io/crates/json-server-rs) [![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[json-server](https://github.com/typicode/json-server) with `--delay` and `--routes`, in one small binary. Point it at a JSON file and get a REST API you can build a frontend against.

```sh
npx json-server-rs db.json
```

![Terminal: the server starts from db.json, then curl reads, filters and adds posts](docs/demo.gif)

It answers the same routes and queries as json-server, apart from [a few differences](#differences-from-json-server).

- **Works with 0.17 and 1.0 queries.** It also keeps `--delay` and `--routes`, which json-server 1.0 removed. See [Moving from json-server](#moving-from-json-server).

- **One 1.7 MB binary.** It runs without Node, and there are no dependencies to install.
- **Fast.** Against Node json-server on a 10,000-item collection, it was 49x to 670x faster on reads, and 4,500x on writes under mixed load ([details](BENCHMARK.md)).
- **Small.** It used about 17 MB of memory with 10,000 items. Node json-server used 73 MB with 100.

| 10,000 items, requests per second | json-server-rs | Node json-server |
|---|---|---|
| `GET /posts/9000` | 167,000 | 3,400 |
| `GET /posts?tag=a&_limit=10` | 131,000–167,000 | 250 |
| `POST /posts` | 107,000 | 290 |
| Reads while writing at the same time | 81,000 | 235 |

These numbers come from one Windows machine with 12 cores, using `oha` as the load tool. See the [historical comparison](BENCHMARK.md#historical-windows-comparison) or [run the reproducible HTTP benchmarks](BENCHMARK.md#http-benchmarks).

## Install

With npm, on Windows, macOS or Linux:

```sh
npm install --save-dev json-server-rs   # or run it once with npx json-server-rs db.json
```

macOS or Linux, with Homebrew:

```sh
brew tap kr1shhna/json-server-rs https://github.com/kr1shhna/json-server-rs
brew trust --formula kr1shhna/json-server-rs/json-server-rs
brew install json-server-rs
```

Windows, with Scoop:

```sh
scoop bucket add json-server-rs https://github.com/kr1shhna/json-server-rs
scoop install json-server-rs
```

Any platform, with Rust:

```sh
cargo install json-server-rs
```

Or download a binary for your platform from the [Releases page](https://github.com/kr1shhna/json-server-rs/releases).

Or run it with Docker, serving `db.json` from the current folder:

```sh
docker run --rm -p 3000:3000 -v "$PWD:/data" ghcr.io/kr1shhna/json-server-rs
```

The image runs as a non-root user, so the mounted folder must be writable by others for changes to be saved.

## Usage

Create a `db.json` file:

```json
{
  "posts": [
    { "id": 1, "title": "Hello", "views": 100, "tag": "news" },
    { "id": 2, "title": "World", "views": 250, "tag": "blog" }
  ],
  "profile": { "name": "typicode" }
}
```

If you installed with `npm install --save-dev`, run these commands from your project folder with `npx` before `json-server-rs`. For example, `npx json-server-rs db.json --port 4000` starts the server on port 4000.

Start the server:

```sh
json-server-rs db.json                   # http://127.0.0.1:3000
json-server-rs db.json --port 4000       # or PORT=4000
json-server-rs db.json --host 0.0.0.0    # reachable from other machines; or HOST=0.0.0.0
json-server-rs db.json -s ./dist         # also serve static files from ./dist
json-server-rs db.json --no-watch        # don't reload when the file is edited by hand
json-server-rs db.json -r routes.json    # rewrite URLs, see Custom routes below
json-server-rs db.json --read-only       # reject changes with 403
json-server-rs db.json --delay 500       # wait 500 ms before each response
```

Then call it:

```sh
curl localhost:3000/posts/1
curl "localhost:3000/posts?views_gte=200"
curl -X POST localhost:3000/posts -H "content-type: application/json" -d '{"title":"New"}'
```

Every array at the top level of the file becomes a collection, and every object becomes a singleton resource. Changes are saved back to the file.

## Moving from json-server

Your `db.json` works as it is. Change the command name and keep the common flags:

| json-server | json-server-rs |
|---|---|
| `json-server --watch db.json` | `json-server-rs --watch db.json` (watching is on by default) |
| `json-server db.json --delay 500` (0.17 only) | `json-server-rs db.json --delay 500` |
| `json-server db.json --routes routes.json` (0.17 only) | `json-server-rs db.json --routes routes.json` |
| `json-server db.json --ro` (0.17 only) | `json-server-rs db.json --ro` |
| `json-server db.js`, `--middlewares` | not supported, since there is no JavaScript engine |
| `--config`, `--id`, `--foreignKeySuffix`, `--snapshots`, `--no-cors`, `--no-gzip`, `--quiet` (0.17 only) | not supported |

Check [Differences from json-server](#differences-from-json-server) before you switch.

## Routes

| Route | What it does |
|---|---|
| `GET /` | `index.html` from a static folder if there is one; else a page of links in a browser, and the whole database as JSON for curl or fetch |
| `GET /db` | the whole database as JSON |
| `GET /posts` | list a collection; see the query parameters below |
| `GET /posts/1` | one item, by id |
| `POST /posts` | add an item; returns `201`, or `409` if the id is already taken |
| `PUT /posts/1` | replace an item |
| `PATCH /posts/1` | merge fields into an item |
| `DELETE /posts/1` | remove an item and return it. Other items' `postId: 1` become `null`; `?_dependent=comments` deletes those comments instead |
| `GET /posts/1/comments` | the comments whose `postId` is 1; takes the same query parameters as a list |
| `POST /posts/1/comments` | add a comment with `postId` set to 1 |
| `GET /profile` | a singleton object |
| `PUT /profile`, `PATCH /profile` | replace or merge a singleton |

## Query parameters

Both json-server 1.0 (`views:gte=100`) and 0.17 (`views_gte=100`) spellings work.

| Parameter | Example | Meaning |
|---|---|---|
| `field=value` | `?tag=news` | exact match. `5` matches the number 5 and the string `"5"`. |
| `:gt`, `:gte`, `:lt`, `:lte` | `?views:gte=100` | numeric comparison (text comparison for non-numbers) |
| `:eq`, `:ne` | `?tag:ne=news` | equal, not equal |
| `:in` | `?tag:in=news,blog` | equal to any of the comma-separated values |
| `:contains`, `:startsWith`, `:endsWith` | `?title:startsWith=hel` | case-insensitive; only matches string values |
| `_like` | `?title_like=^hel` | case-insensitive regular expression on any value's text |
| `_where` | `?_where={"or":[{"views":{"gte":100}},{"tag":{"eq":"news"}}]}` | a JSON filter, as in json-server 1.0: `{field: {op: value}}`, nested objects for nested fields, and `or` lists. Adds to the other filters. Invalid JSON returns `400`. |
| `q` | `?q=hello` | case-insensitive search across all of an item's values |
| `_sort` | `?_sort=tag,-views` | sort by one or more fields; `-` means descending. 0.17's `_order=desc` also works. Items missing the field go last. |
| `_page`, `_per_page` | `?_page=2&_per_page=10` | 1.0 pagination: returns `{first, prev, next, last, pages, items, data}` |
| `_page`, `_limit` | `?_page=2&_limit=10` | 0.17 pagination: returns a plain array |
| `_start`, `_end` | `?_start=20&_end=30` | 0.17 slice; `_limit` can replace `_end` |
| `_embed` | `?_embed=comments`, `?_embed=post` | attach children (`comments` whose `postId` is the post's id) or a parent (the `post` whose id is the item's `postId`). Repeat it or use commas for more. |
| `_expand` | `?_expand=post` | 0.17 name for attaching a parent |

Fields can be nested paths: `?author.name=Ann`, `?tags.0=news`, `?_sort=author.age`.

Parameters combine with AND. A filter on a field an item does not have never matches, `:ne` included, as in json-server 1.0. List responses include an `X-Total-Count` header with the number of matches before pagination. `_embed` also works on single items, like `/posts/1?_embed=comments`.

Relations use English plurals: `posts` ↔ `postId`, `categories` ↔ `categoryId`. Irregular plurals like `people` are not recognised.

## Behaviour

- **Ids.** A `POST` without an `id` gets the next number after the highest id ever seen in that collection. String ids also work. `PUT` and `PATCH` never change an item's id.
- **Saving.** Writes are saved to the file at most every 250 ms, so a burst of writes becomes one file write. Each save replaces the database atomically and requires a writable parent directory. Mount the whole directory in Docker. `Ctrl+C` or Unix `SIGTERM` (including `docker stop`) saves anything pending before the server exits. If the process crashes, the last 250 ms of writes can be lost.
- **Key order.** Responses and the saved file keep the key order of your JSON.
- **CORS.** Every origin is allowed, so browser apps can call the server.
- **Local by default.** The server listens on `127.0.0.1` unless you pass `--host`. It has no authentication, so only expose it on networks you trust.
- **Watching.** Edits you make to the file by hand are picked up within about half a second. If the edited file is not valid JSON, the server logs the error and keeps serving the data it has.
- **Custom routes.** `-r routes.json` rewrites URLs before they reach the API, in json-server 0.17's format: `{"/api/*": "/$1", "/blog/:id": "/posts/:id", "/by/:tag": "/posts?tag=:tag"}`. The first matching pattern wins, and the request's own query string is kept. Patterns cannot match on the query string.
- **Static files.** `./public` is served if it exists, plus every `-s` folder, in that order. API names win: a file called `posts` is hidden by the `posts` collection.

## Differences from json-server

These parts are different or missing:

- New items get the next number as their id. json-server 1.0 uses random strings.
- `_dependent` deletes only the items that pointed at the deleted one. json-server 1.0 also deletes items whose foreign key was already `null`.
- In `_where`, a plain value like `{"tag": "news"}` means equality. json-server 1.0 never matches it.
- `_where` is added to the other filters in the URL, and invalid JSON returns `400`. In json-server 1.0 a valid `_where` replaces the other filters, and an invalid one is ignored.
- `_like` case-insensitivity covers ASCII letters only when the pattern uses regex syntax.
- JavaScript data files and middleware (`--middlewares`) can't run, since there is no JavaScript engine.
- JSON5 data files, and 0.17's `--snapshots`, `--id` and `Link` pagination headers, are not supported.

## How it is fast

- **Indexes.** Lookups by id use an index. Exact-match filters use an index that is built on first use and kept current by every write. `q=` searches a precomputed lowercase text buffer with a single SIMD substring search.
- **Locking.** Reads run in parallel under a read-write lock.
- **Response cache.** A repeated `GET` is served from a cache of serialized responses. Any write clears the cache, so a reply never misses a write that finished before the request arrived.
- **Writes** are batched to disk in the background.

## Development

```sh
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

## License

MIT
