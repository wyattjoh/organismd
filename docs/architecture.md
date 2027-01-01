# How Organism works

- **An App** is one Worker, or several joined by service bindings. It runs as one **Instance**, a workerd process in its own Landlock sandbox, and keeps its data under one **Prefix** in your bucket.
- **organismd** starts, watches and replaces Instances. It never sits in an App's request path.
- **A deploy** builds the Workers into **Artifacts**, then **Commits** them together. organismd starts the new Instance beside the old one and switches once it is ready, which is a **Roll**.
- **An export** of a class's Durable Objects stops the App. A **Copier Instance**, workerd without any of the App's code, reads the objects in its place, and then the App starts again. **An import** writes them the same way. If it fails halfway, the App stays stopped until the import is repeated or discarded.
- **The bucket holds everything that matters:** App data, and under `_organism/` the Registry, Artifacts, request metrics, Alchemy state and sealed secrets. A new host can restore the Organism from it, with the config, credentials and secrets identity.
- **Leases** keep two daemons from owning one bucket, and two deploys from changing one stack and stage at once.

The website explains this with [diagrams](https://organismd.dev/docs/architecture). [CONTEXT.md](../CONTEXT.md) defines the terms, the [decisions](adr/) give the reasons, and the `operate-organism` skill has the [full detail](../skills/operate-organism/references/architecture.md).
