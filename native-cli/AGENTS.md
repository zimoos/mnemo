# Native CLI local build workflow

On macOS use task verify in native-cli for a full local check, or task check, task test and task build separately. Each Task run isolates Cargo output and cleans it on exit. Preserve dist/mnemo and any requested delivery copies. If Task is unavailable or interrupted, isolate both Cargo directories per invocation and verify cleanup after success or failure. Never clean shared target directories or another job's outputs.
