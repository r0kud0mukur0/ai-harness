# Policy site

A static copy of [`docs/PRIVACY.md`](../docs/PRIVACY.md), for the privacy policy URL that App Store Connect asks for.

## Publish on Cloudflare Pages (free)

1. Cloudflare dashboard › **Workers & Pages › Create › Pages › Connect to Git**, and pick this repository.
2. Build settings:
   - Framework preset: **None**
   - Build command: `python site/build.py`
   - Build output directory: `site/dist`
3. Deploy. The page is served at `https://<project>.pages.dev/privacy/`.
4. Optional: **Custom domains › Set up a domain** to serve it from your own hostname, for example `harness.example.com/privacy/`.

Every push to the main branch rebuilds the page, so the policy stays in step with `docs/PRIVACY.md`.

GitHub Pages works the same way: run `python site/build.py` in a workflow and publish `site/dist`.

## Preview locally

```sh
python site/build.py
python -m http.server -d site/dist 8000
```
