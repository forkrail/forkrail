# Next's image library, in the package or not

A build leaves Next's image library (sharp) out of a package that nothing in the app would load it from (`crates/cli/src/next_images.rs`). These are the apps that check it: one small app with `next/image` in the App Router and the Pages Router, on each Next version, in six variants that use the library or don't (`make.sh` lists them).

    ./make.sh /tmp/apps 14.2.35 16.5.3        # /tmp/apps/<version>/<variant>
    forkrail build --out OUT --request REQUEST /tmp/apps/16.5.3/plain   # the build log says which way it went, and why
    node check.mjs plain https://...          # a deployed one: its pages, and every image in them

The images are answered by the router (`plain`, `route`), by Next's own optimizer in the app (`mwall`, and `/pic` of `rewrite`), so only a deployment behind a router shows all of it.
