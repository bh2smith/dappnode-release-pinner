# Action

The GitHub Action, written in TypeScript, that requests a pin for one published release. See [the design](../docs/design.md#the-action-requests-one-published-release).

Not implemented yet.

## Development

```sh
npm ci
npm run format:check && npm run lint && npm run typecheck && npm test
npm run build   # commit the updated dist/ with every source change
```

CI fails when `dist/` does not match the source.
