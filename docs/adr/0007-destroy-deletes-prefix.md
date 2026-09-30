# Destroying an App deletes its Prefix; default App names include Alchemy's instance ID

Removing an `Organism.App` deletes its whole Prefix, matching Alchemy's rule that delete means gone. There is no keep-data mode. Alchemy replaces a resource by creating the new one before deleting the old, so if the old and new App resolved to the same Prefix, the delete would wipe the new App's data. To prevent that, the default App name is Alchemy's full physical name including the instance ID. A Replacement therefore always gets a fresh, empty Prefix, and deleting the old one is safe. For a Host claimed by both the old and new App, the newest claim wins, so traffic cuts over to the new App.

## Consequences

- A Replacement resets the App's data. Renaming a logical ID must use `Alchemy.renamedFrom` so it doesn't trigger one.
- A pinned `name` that collides with a live App is refused.
