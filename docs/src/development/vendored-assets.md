# Updating Vendored Frontend Assets

Docs.rs keeps some frontend dependencies in the repository so builds do not
depend on downloading assets at runtime.

## Font Awesome

Icons are rendered with the Font Awesome Free webfont. Two things are vendored
from the official [web download](https://fontawesome.com/download):

- `crates/bin/docs_rs_web/static/font-awesome.css` and the `fa-*.woff2` files
  next to it. The CSS is the stock `css/all.min.css` with the font paths made
  relative, so they inherit the stylesheet's versioned prefix.
- `crates/bin/docs_rs_web/assets/fontawesome/icons.json` (the download's
  `metadata/icons.json`) and `LICENSE.txt`. The JSON is large and is excluded
  from the Docker build context. `just update-fontawesome-icons` turns it into
  `icons.txt`, which lists every icon name with its free styles. The web crate's
  build script reads only `icons.txt` to generate the typed icon names
  (`crate::icons::IconGear`, ...) and the `Solid`/`Regular`/`Brands` style
  traits, so using an icon in a style it doesn't exist in fails to compile.

When updating Font Awesome, take everything from the same release of the web
download:

1. Copy `webfonts/fa-*.woff2` into `crates/bin/docs_rs_web/static/`.
2. Copy `css/all.min.css` to `crates/bin/docs_rs_web/static/font-awesome.css`
   and change the font paths from `url(../webfonts/fa-*.woff2)` to
   `url(fa-*.woff2)`, e.g. with `sed -i 's#\.\./webfonts/##g'`. Then re-add the
   "This file is modified in one way" note below the license header (see the
   current file).
3. Copy `metadata/icons.json` and `LICENSE.txt` into
   `crates/bin/docs_rs_web/assets/fontawesome/`.
4. Run `just update-fontawesome-icons`.
5. Run:

```console
$ cargo test --package docs_rs_web
```

## Pure CSS

The minified Pure CSS files and their license live under
`crates/bin/docs_rs_web/vendor/pure-css/`. The web crate's build script reads
`pure-min.css` and `grids-responsive-min.css` from that directory and combines
them with the site's generated CSS.

When updating Pure CSS, replace those minified files from an official
[Pure CSS release](https://purecss.io/start/), update the vendored license when
needed, and run:

```console
$ cargo test --package docs_rs_web
$ just prepare-gui-tests run-gui-tests
```

For the container integration path, set both CLI modes to `docker` and run
`just prepare-gui-tests run-gui-tests-e2e` instead.
