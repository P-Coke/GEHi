# Contributing

## Development

```powershell
pip install -e .
python -m unittest discover -s tests
python -m build
```

## Scope

- Keep the package self-contained under `src/gehi`
- Avoid reintroducing runtime dependencies on sibling repositories
- Prefer small, reviewable changes with matching tests

## Testing

- Unit and smoke tests must pass locally
- Real network validation remains manual and should be documented in PR notes when relevant
