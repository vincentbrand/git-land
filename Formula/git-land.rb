# Homebrew formula for git-land.
#
# This repository doubles as its own tap:
#
#   brew tap vincentbrand/git-land https://github.com/vincentbrand/git-land
#   brew install --HEAD vincentbrand/git-land/git-land
#
# There is no tagged release yet, so the formula builds from the tip of
# `main` (--HEAD). Upgrade with `brew upgrade --fetch-HEAD git-land`.
class GitLand < Formula
  desc "Check branches locally with act, batch the green ones, send one PR"
  homepage "https://vincentbrand.github.io/git-land/"
  license "MIT"
  head "https://github.com/vincentbrand/git-land.git", branch: "main"

  depends_on "rust" => :build
  depends_on "act"
  depends_on "gh"

  uses_from_macos "git"

  def install
    system "cargo", "install", *std_cargo_args
  end

  def caveats
    <<~EOS
      git-land also needs a running Docker daemon for its local checks, e.g.:
        brew install --cask docker-desktop     # then start Docker Desktop once
      or, without Docker Desktop:
        brew install colima docker && colima start

      Log in to GitHub once so batches can be handed off:
        gh auth login

      Then, inside a repository:
        git land doctor
    EOS
  end

  test do
    assert_match "git-land", shell_output("#{bin}/git-land --version")
  end
end
