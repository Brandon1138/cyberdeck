
const { spawnSync } = require("node:child_process");
const shell = process.argv[1];
const environment = { ...process.env };
const probe = spawnSync(shell, ["--noprofile", "--norc", "-c", "(( BASH_VERSINFO[0] >= 4 ))"], {
  env: { ...environment, BASH_ENV: "/dev/null" }, stdio: "ignore", timeout: 3000,
});
const posix = Object.hasOwn(environment, "POSIXLY_CORRECT")
  || (environment.SHELLOPTS ?? "").split(":").includes("posix");
let args = [shell, "-li"];
// Apple Bash 3.2 ignores POSIX ENV startup. Preserve its existing popup, and the operator's
// explicitly selected POSIX startup rules, rather than replaying profiles after startup.
if (probe.status === 0 && !posix) {
  environment.CYBERDECK_SHELL_BASH_OPTIONS = environment.BASHOPTS ?? "";
  environment.CYBERDECK_SHELL_ENV_SET = Object.hasOwn(environment, "ENV") ? "1" : "0";
  environment.CYBERDECK_SHELL_ENV = environment.ENV ?? "";
  // ENV expands this fixed expression once; quotes/newlines/$(...) in the path remain data.
  environment.ENV = "$CYBERDECK_SHELL_BASH_INIT";
  args = [shell, "--posix", "-li"];
}
process.execve(shell, args, environment);
