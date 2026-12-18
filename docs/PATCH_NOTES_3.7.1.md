# AmericasM 3.7.1

## Server owners and script makers

- **React NUI pages load again.** The client refused a NUI script with 403 when its text held the XML namespace names React DOM ships (`http://www.w3.org/2000/svg`, `.../1998/Math/MathML`, `.../XML/1998/namespace` and friends) or React's error link `https://react.dev/errors/`. These are identifiers and message text the page never loads, so a NUI page built with React 19 (or one that calls `document.createElementNS` with a namespace) now loads. Real external URLs in NUI files are still refused, and the page's content security policy still blocks every outside request. (#318)

Everything from 3.7.0 is included.
