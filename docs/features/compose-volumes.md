# Docker Compose volumes

A Git or uploaded-source deployment runs Compose from a checkout that Temps deletes when the deployment ends. Containers never mount that checkout: before they start, Temps moves what they mount from the repository to a place that lasts. This happens on the control plane and on worker nodes, each under its own data directory.

## What each form gets

| In the Compose file | Where containers read it from | Across deployments |
|---|---|---|
| `./config:/etc/app:ro` or `read_only: true`, in the repository (file or directory) | A copy for that deployment, in `<data dir>/compose-files/<project>/<generation>/` | Exactly the repository content of the deployed commit, also after a rollback, unless the path already has [storage](#when-a-path-becomes-read-only-or-leaves-the-repository) |
| `configs:` or `secrets:` with `file:` | Same, separate from volumes of the same path | Exactly the repository content of the deployed commit |
| `./data:/var/lib/app`, in the repository and writable (file or directory) | Storage for that path, in `<data dir>/compose/<project>/binds/` | Follows the repository until the application changes anything in it, then kept as it is ([rule](#writable-paths-that-are-in-the-repository)) |
| `./data:/var/lib/app`, not in the repository | The same kind of storage, created empty | Data is kept |
| Named volumes | Docker | Data is kept |
| Named volume with `driver_opts` `device: ./path` (needs an exception) | The same storage as a writable path | As for a writable path |
| Absolute host path, or a path outside the project (needs an exception) | That host path | Not managed by Temps |
| `configs:` with `content:` or `environment:` | Docker Compose | The deployed content |
| `env_file`, `label_file`, `extends`, `include`, build contexts | Read while deploying; nothing is mounted | The deployed content |

Paths inside `extends` and `include` files are handled the same way. `develop.watch` is not used. A stack written entirely in Temps, without a repository, runs from `<data dir>/compose/<project>/`, which is not deleted.

A path counts as read-only only when every service that mounts it does so read-only. Mount options such as `:z` and `:Z`, and permission bits (without set-user-ID, set-group-ID and sticky), are kept. Symbolic links inside a mounted directory stay links, and are resolved inside the container. Mounting the whole repository (`.:/app`) leaves out its `.git` directory and files Temps generates.

## Writable paths that are in the repository

A volume is Temps' or the application's as a whole:

| The volume, once the previous containers have stopped | What a deployment does |
|---|---|
| Does not exist | Creates it from the repository |
| Is exactly what Temps last put there | Replaces all of it with the repository's version, also when that version has fewer files or is a rollback |
| Differs in anything | Leaves all of it as it is, and the deployment log names it |

Anything means any file, directory or link (hard links too) added, changed, renamed or deleted, its content, its permissions or its owner; anything that cannot be read or is not a file, directory or link; and a missing or unreadable record of what Temps put there. Content is compared, never times. A volume that a container still uses is left too, also when the container is started while the volume is replaced. If the repository's version has not changed either, there is nothing to report.

Files of one volume are never mixed: a database and its journal (`app.db` and `app.db-wal`) always stay together.

### Configuration and data in the same directory

From the moment the application writes to such a directory, the repository's configuration in it is **not updated any more**, by a new version or by a rollback. Keep them apart:

- Mount files that belong to the repository with `:ro`, from their own path. They then always match the deployed commit.
- Use a named volume, or a path that is not in the repository, for data.
- An image that changes the owner or permissions of its configuration when it starts makes it the application's too. Mount it `:ro`.

To start a path again from the repository, stop the stack, move its directory under `binds/` somewhere else (the deployment log shows its path), and deploy.

### When a path becomes read-only or leaves the repository

A path that has storage keeps it: its containers mount the same files, read-only if the Compose file says so. Untouched storage goes on following the repository; storage the application wrote to stays as it is.

### When a path changes

Storage is named after the path as it is written in the Compose file, and Temps remembers which directory of the repository it belongs to. A different path to the same directory finds the same storage (`./data` in `deploy/compose.yml`, then `./deploy/data` in `compose.yml`). Moving the Compose file and leaving the path as it is keeps the storage too. A path to another directory starts with new storage; the previous one stays in `binds/`. Copy its files while the stack is stopped.

### Paths inside each other

Different paths have separate storage, even when one is inside the other. With `./public:/public` in one service and `./public/uploads:/uploads` in another, what one writes does not appear in the other; the deployment log warns about it. Mount the same path in both to share files.

### If a deployment fails

The running stack is stopped for the new one, but its containers are kept until Compose replaces them. When a deployment fails before that (stopping the stack fails, a volume cannot get its content, Compose cannot create a container, or it is cancelled), Temps puts the volumes back as they were and starts those same containers again, dependencies first. A service that depends on another with `condition: service_healthy` waits for it, for at most two minutes in all. The failure reason says so.

- If they cannot be started again, or one of them ends within the first seconds, the failure reason says that the application is stopped, why, and the command that starts it (`docker start ...`). Nothing of the old stack is removed.
- Once Compose has removed a container of the old stack, or started a new one, the old stack is not started again: its containers are gone, and the new version may already have changed the data. This is the case when one of several services was replaced and the next one cannot be created, when a container cannot start, or when the stack does not become ready. The failed stack is kept for its logs, as before, and the next deployment replaces it.
- Containers that were stopped and started again may be given other ports on the host. Temps routes to the new ones.
- A container that mounts something from the checkout of an earlier version is not started when that is gone: Docker would refuse a missing file, and start it with an empty directory in place of a missing directory. The failure reason then says that the application is stopped and cannot be restarted as it was, and names the container and the path. It runs again once a deployment succeeds.

### If a deployment is interrupted

A volume is replaced by renaming the new content into place after the old content was renamed aside, inside `binds/.temps-swap/`. The next deployment completes or undoes whatever was left half done before anything starts. If Temps itself ends between stopping the old stack and starting the new one, the stack stays stopped until then, or until you start its containers. The old content stays there as `*.old` until the next deployment, which reads it again and removes it only if it is still exactly what Temps once put there. In the unlikely case that something wrote to it meanwhile, it is kept as `*.kept-*` and the deployment log shows its path. Temps never deletes those.

## Limits and cleanup

- One deployment copies at most 1 GiB and 200,000 files out of the repository. A deployment that needs more, or more disk space than is free, is refused before the running stack is stopped.
- A read-only copy is removed once another deployment of the project is running and no container, running or stopped, mounts it.
- Content that Temps replaced takes disk space until the next deployment, as above.
- Nothing else is removed: not by a deployment, a rollback, a failed deployment, removing a service or an upgrade.
- Deleting an environment or a project removes its containers. Its Compose storage (`<data dir>/compose/<project>/`) stays on the machine, as before; remove it by hand when nothing in it is needed.

## Stacks deployed by an earlier version

Earlier versions mounted paths that are in the repository from the checkout itself. On the control plane the checkout is deleted when the deployment ends, so those containers see an empty directory or a deleted file, and a restart fails or finds an empty directory that Docker created. A worker keeps the checkout of the running deployment.

At startup, Temps and each worker log a warning naming every service that mounts a checkout that no longer exists. Nothing is changed. **Redeploy these environments**: the new containers use the storage described above.

Temps never copies, moves or deletes files in an earlier checkout. If a container can still write to one that has files in it, and the path has no storage yet, the deployment is **refused** while the stack keeps running. The failure reason, in the console, the CLI (`deploy status`) and the deployment log, has the exact commands for your paths:

```bash
# On the machine that runs the stack, as root. The containers must be stopped:
# a copy of files that are being written, above all of a database, can be unusable.
docker stop <containers>
cp -a -- '<old checkout>/data' '<data dir>/compose/<project>/binds/<path>.copy-<id>' \
  && mv -- '<data dir>/compose/<project>/binds/<path>.copy-<id>' '<data dir>/compose/<project>/binds/<path>'
```

Then deploy again, without starting the containers in between. What you copied is the application's: Temps leaves it as it is and does not put repository content into it. If you do not need the files, the message also has the command that moves them away, and the volume starts from the repository.

- This also happens to files that were never changed, because Temps does not guess which ones were.
- If the files appear only after the deployment was prepared, the stack is stopped, checked and started again, and the deployment is refused in the same way.
- If that is too much to show, the message names a file on that machine with all of the commands (`<data dir>/compose-files/.volumes/<project>/volumes-to-copy.txt`).
- If the files of one volume are in more than one checkout directory, combine them in one and move the others away first. The message has the commands.
- A symbolic link on the path, or something that cannot be read, is refused too. Temps proposes no copy through a link: look at what is there first.
- A named volume created with a `device` in a checkout keeps that directory in Docker. The message has the commands to copy the files and remove the volume, which does not delete the directory.
- Files of a path that is no longer mounted stay where they are; the deployment log says where.
- If the files are gone, the deployment log names the service and the volume. Restore the data from a backup into the directory under `binds/` before you deploy.
- A worker never removes a checkout from an earlier version; it logs its path.
