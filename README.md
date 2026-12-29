# termweb

A web browser that runs entirely in the terminal, written in Rust. It is meant for Linux machines without a GUI (local console or SSH) and also works on macOS.

It has its own lightweight HTML engine without JavaScript. For pages that need JavaScript it can drive a headless Firefox instead.

## Features

- Readable pages with numbered links, tables, forms and a reader mode
- Tabs, bookmarks, persistent history, cookies and file downloads
- Search within a page, mouse support, address suggestions
- Inline images in terminals with graphics support (kitty, Ghostty, WezTerm)
- YouTube search and video playback through `mpv`
- JavaScript mode using headless Firefox (click buttons, fill in forms)
- English and Polish interface, settings page

## Requirements

- A recent stable Rust toolchain (edition 2024)
- Optional: `mpv` for images and video
- Optional: `yt-dlp` and Deno for YouTube
- Optional: Firefox or Firefox ESR for JavaScript mode

## Install

```sh
git clone https://github.com/Aquinnos/termweb
cd termweb
cargo install --path .
```

## Usage

```sh
termweb                                   # start with an empty tab
termweb https://news.ycombinator.com      # open a page
termweb rust borrow checker               # search the web
termweb --js https://quotes.toscrape.com/js/
termweb --images off https://en.wikipedia.org/wiki/Cat
termweb --video tct                       # video as text blocks, e.g. over SSH
```

Inside the browser, press `g` and type `:yt big buck bunny` to search YouTube.

The manual page has more examples: `man ./man/termweb.1`.

## Keys

| Key | Action |
|---|---|
| `g`, `/` | Edit address, search query or `:yt <query>` |
| `Delete`, `Ctrl+U` | Clear the whole input field (`fn`+`delete` on a MacBook) |
| number + `Enter` | Open a link, image or form field |
| `j` `k`, arrows, `Space` | Scroll |
| `h`, `l` | Back, forward |
| `f`, `n`, `N` | Find on page, next, previous |
| `r` / `i` / `m` | Reader mode / images / mouse capture |
| `t`, `x`, `[`, `]` | New tab, close tab, switch tabs |
| `b`, `B`, `d` | Add bookmark, list bookmarks, delete bookmark |
| `H`, `c` | History, clear history |
| `D`, `X` | Download selected link, cancel download |
| `J` | Toggle JavaScript mode |
| `S` | Settings |
| `?` | Full help |
| `q` | Quit |

## Configuration

Settings are stored in `~/.config/termweb/config.json` and can be changed on the settings page (`S`). Command line options override them. `TERMWEB_SEARCH` overrides the search engine with a URL template containing `{}`.

History, bookmarks and cookies are stored in `~/.local/share/termweb/`. Downloads go to `$XDG_DOWNLOAD_DIR` or `~/Downloads`.

## Limitations

- No CSS. Without `--js`, pages rendered in the browser by JavaScript look empty or incomplete.
- Sites that block automated or script-less browsers, such as Google sign-in, do not work.
- Forms with a password are only sent over `https`.
- JavaScript mode opens a Firefox debugging port on localhost without authentication. Do not use it on a machine shared with untrusted users.
- Over SSH, video sound plays on the remote machine.
- The `drm` video mode (bare Linux console) has not been tested yet.

## License

MIT
