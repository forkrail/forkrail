# node-nest

A NestJS app built with `tsc` (`npm run build` writes `dist/main.js`, with the decorator metadata
NestJS's constructor injection needs), as Vercel's NestJS preset takes it.

- `GET /?name=ada`: the framework, Node version and a greeting from an injected service
- `POST /echo`: a JSON body back, and a line in the logs
- `GET /items/42`: a route with a parameter
