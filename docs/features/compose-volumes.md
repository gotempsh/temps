# Docker Compose volumes

A Git or uploaded-source deployment runs Compose from a checkout that Temps deletes when the deployment ends. Containers never mount that checkout: before they start, Temps moves what they mount from the repository to a place that lasts. This happens on the control plane and on worker nodes, each under its own data directory.

## What each form gets

| In the Compose file | Where containers read it from | Across deployments |
|---|---|---|
| `./config:/etc/app:ro` or `read_only: true`, in the repository (file or directory) | A copy for that deployment, in `<data dir>/compose-files/<project>/<generation>/` | Exactly the repository content of the deployed commit, also after a rollback, unless an [earlier writable mount holds data](#making-a-writable-path-read-only) |
| `configs:` or `secrets:` with `file:` | Same, separate from volumes of the same path | Exactly the repository content of the deployed commit |
| `./data:/var/lib/app`, in the repository and writable (file or directory) | Storage for that path, in `<data dir>/compose/<project>/binds/` | Data is kept; repository content follows the [rule below](#writable-paths-that-are-in-the-repository) |
| `./data:/var/lib/app`, not in the repository | The same kind of storage, created empty | Data is kept |
| Named volumes | Docker | Data is kept |
| Named volume with `driver_opts` `device: ./path` (needs an exception) | The same storage as a writable path | Data is kept |
| Absolute host path, or a path outside the project (needs an exception) | That host path | Not managed by Temps |
| `configs:` with `content:` or `environment:` | Docker Compose | The deployed content |
| `env_file`, `label_file`, `extends`, `include`, build contexts | Read while deploying; nothing is mounted | The deployed content |

Paths inside `extends` and `include` files are handled the same way. `develop.watch` is not used. A stack written entirely in Temps, without a repository, runs from `<data dir>/compose/<project>/`, which is not deleted.

A path counts as read-only only when every service that mounts it does so read-only. Mount options such as `:z` and `:Z`, and permission bits (without set-user-ID, set-group-ID and sticky), are kept. Symbolic links inside a mounted directory stay links, and are resolved inside the container. Mounting the whole repository (`.:/app`) leaves out its `.git` directory and files Temps generates.

## Writable paths that are in the repository

Temps records the content it last wrote for each file. On the next deployment, after the previous containers have stopped:

| The file in storage | What happens |
|---|---|
| Does not exist and Temps never wrote it | Written from the repository |
| Is still exactly what Temps last wrote | Follows the repository |
| Was created or changed by the application | Kept. If the repository changed it too, the deployment log says so |
| Was deleted by the application | Stays deleted. If the repository changed it, the deployment log says so |
| Left the repository | Stays |

A rollback is a deployment of an older commit, so unchanged files go back to that commit's version and application data stays. A database file with a non-empty `-wal` or `-journal` file next to it is never replaced.

Recommendations:

- Mount files that belong to the repository with `:ro`. They then match the deployed commit, unless an [earlier writable mount holds data](#making-a-writable-path-read-only).
- Use a named volume, or a path that is not in the repository, for data.
- To start a path again from the repository, stop the stack and remove its directory under `binds/`. Temps never removes one.

### Making a writable path read-only

The first deployment after adding `:ro` still mounts the storage, because the previous containers can write to it until they stop. Once a read-only deployment is running, the next one mounts a copy of the repository instead, but only if the application never created, changed or deleted a file there. Otherwise the stored files stay mounted, and the deployment log says so.

### Paths inside each other

Different paths have separate storage, even when one is inside the other. With `./public:/public` in one service and `./public/uploads:/uploads` in another, what one writes does not appear in the other; the deployment log warns about it. Mount the same path in both to share files.

If a path was deployed while it was not in the repository, and its storage has data, the repository's content is not mixed into it. The deployment log says so.

## Limits and cleanup

- One deployment copies at most 1 GiB and 200,000 files out of the repository. A deployment that needs more, or more disk space than is free, is refused before the running stack is stopped.
- A read-only copy is removed once another deployment of the project is running and no container, running or stopped, mounts it.
- Nothing else is removed: not by a deployment, a rollback, a failed deployment or an upgrade. Deleting a project keeps its Compose volumes, as before.

## Stacks deployed by an earlier version

Earlier versions mounted paths that are in the repository from the checkout itself. On the control plane the checkout is deleted when the deployment ends, so those containers see an empty directory or a deleted file, and a restart fails or finds an empty directory that Docker created.

- At startup, Temps and each worker log a warning naming every service that mounts a checkout that no longer exists. Nothing is changed.
- **Redeploy the environment.** The new containers use the storage described above.
- If the previous files still exist (a worker keeps the checkout of the running deployment, and a restarted container may have written to the recreated directory), they are copied to the new storage first: files that are not in the repository, and the application's version of those it changed, replaced with a link, or restored with an older date. A database with a non-empty `-wal` or `-journal` file is copied together with it. The original stays in place. This also covers a path that is no longer in the repository. Up to 10 GiB and 1,000,000 files are copied, which is checked again after building and pulling and while copying; with more, or with files Temps cannot read, the deployment is refused before the running stack is stopped, and says where to copy them. The same applies to a volume Temps can only reach through a symbolic link. If the files grow past the limits or the free space in the moment the stack stops, the deployment fails with the stack stopped; the original files are unchanged, and copying them to the directory in the message and deploying again starts it.
- A named volume created with a `device` in a checkout keeps that directory in Docker, so the deployment is refused before the running stack is stopped. The message says where to copy the files and which volume to remove; Temps does not remove it.
- If they are gone, the deployment log names the service and the volume. Restore the data from a backup into the directory under `binds/`.
- A worker never removes a checkout from an earlier version; it logs its path.
