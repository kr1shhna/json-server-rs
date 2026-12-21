# json-server-rs

A full fake REST API from a JSON file, in one small, fast binary. It does what [json-server](https://github.com/typicode/json-server) does, with no Node and no `npm install`.

```sh
json-server-rs db.json
```

- **One 1.6 MB binary.** No runtime and no dependencies to install.
- **Fast.** Against Node json-server on a 10,000-item collection, it was 49x to 670x faster on reads, and 4,500x on writes under mixed load ([details](BENCHMARK.md)).
- **Small.** It used about 17 MB of memory with 10,000 items. Node json-server used 73 MB with 100.

| 10,000 items, requests per second | json-server-rs | Node json-server |
|---|---|---|
| `GET /posts/9000` | 167,000 | 3,400 |
| `GET /posts?tag=a&_limit=10` | 131,000–167,000 | 250 |
| `POST /posts` | 107,000 | 290 |
| Reads while writing at the same time | 81,000 | 235 |

These numbers come from one Windows machine with 12 cores, using `oha` as the load tool. [BENCHMARK.md](BENCHMARK.md) has every test, the method, and the limits.

## Install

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

Or download a binary for your platform from the [Releases page](https://github.com/kr1shhna/json-server-rs/releases), or build from source with Rust installed:

```sh
cargo install --git https://github.com/kr1shhna/json-server-rs
```

Or run it with Docker, serving `db.json` from the current folder:

```sh
docker build -t json-server-rs .
docker run --rm -p 3000:3000 -v "$PWD:/data" json-server-rs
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

Start the server:

```sh
json-server-rs db.json                   # http://127.0.0.1:3000
json-server-rs db.json --port 4000       # or PORT=4000
json-server-rs db.json --host 0.0.0.0    # reachable from other machines; or HOST=0.0.0.0
json-server-rs db.json -s ./dist         # also serve static files from ./dist
json-server-rs db.json --no-watch        # don't reload when the file is edited by hand
```

Then call it:

```sh
curl localhost:3000/posts/1
curl "localhost:3000/posts?views_gte=200"
curl -X POST localhost:3000/posts -H "content-type: application/json" -d '{"title":"New"}'
```

Every array at the top level of the file becomes a collection, and every object becomes a singleton resource. Changes are saved back to the file.

## Routes

| Route | What it does |
|---|---|
| `GET /` | `index.html` from a static folder if there is one, else the whole database |
| `GET /posts` | list a collection; see the query parameters below |
| `GET /posts/1` | one item, by id |
| `POST /posts` | add an item; returns `201`, or `409` if the id is already taken |
| `PUT /posts/1` | replace an item |
| `PATCH /posts/1` | merge fields into an item |
| `DELETE /posts/1` | remove an item |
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
| `_like` | `?title_like=hel` | case-insensitive substring of any value's text |
| `q` | `?q=hello` | case-insensitive search across all of an item's values |
| `_sort` | `?_sort=tag,-views` | sort by one or more fields; `-` means descending. 0.17's `_order=desc` also works. Items missing the field go last. |
| `_page`, `_per_page` | `?_page=2&_per_page=10` | 1.0 pagination: returns `{first, prev, next, last, pages, items, data}` |
| `_page`, `_limit` | `?_page=2&_limit=10` | 0.17 pagination: returns a plain array |
| `_start`, `_end` | `?_start=20&_end=30` | 0.17 slice; `_limit` can replace `_end` |
| `_embed` | `?_embed=comments`, `?_embed=post` | attach children (`comments` whose `postId` is the post's id) or a parent (the `post` whose id is the item's `postId`). Repeat it or use commas for more. |
| `_expand` | `?_expand=post` | 0.17 name for attaching a parent |

Parameters combine with AND. A filter on a field an item does not have never matches, `:ne` included, as in json-server 1.0. List responses include an `X-Total-Count` header with the number of matches before pagination. `_embed` also works on single items, like `/posts/1?_embed=comments`.

Relations use English plurals: `posts` ↔ `postId`, `categories` ↔ `categoryId`. Irregular plurals like `people` are not recognised.

## Behaviour

- **Ids.** A `POST` without an `id` gets the next number after the highest id ever seen in that collection. String ids also work. `PUT` and `PATCH` never change an item's id.
- **Saving.** Writes are saved to the file at most every 250 ms, so a burst of writes becomes one file write. `Ctrl+C` saves anything pending before the server exits. If the process crashes, the last 250 ms of writes can be lost.
- **Key order.** Responses and the saved file keep the key order of your JSON.
- **CORS.** Every origin is allowed, so browser apps can call the server.
- **Local by default.** The server listens on `127.0.0.1` unless you pass `--host`. It has no authentication, so only expose it on networks you trust.
- **Watching.** Edits you make to the file by hand are picked up within about half a second. If the edited file is not valid JSON, the server logs the error and keeps serving the data it has.
- **Static files.** `./public` is served if it exists, plus every `-s` folder, in that order. API names win: a file called `posts` is hidden by the `posts` collection.

## Differences from json-server

These parts are different or missing:

- New items get the next number as their id. json-server 1.0 uses random strings.
- `DELETE` does not remove or unlink related items (1.0's `_dependent`).
- `_where` (1.0's JSON filter with `or`) is not supported.
- `_like` is a substring match, not a regular expression.
- `GET /` returns JSON rather than an HTML page when there is no `index.html`.
- There are no custom routes or middleware.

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
