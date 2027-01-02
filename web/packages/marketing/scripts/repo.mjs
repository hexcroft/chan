// The GitHub repository chan is developed and released from. Links on the
// site name it.

export const githubRepo = "hexcroft/chan";
export const githubRepoUrl = `https://github.com/${githubRepo}`;

// Actions reads releases from the repository running the workflow.
// Local runs default to the same repository as the site's links.
export function releaseRepo(env = process.env) {
  return env.GITHUB_REPOSITORY || githubRepo;
}
