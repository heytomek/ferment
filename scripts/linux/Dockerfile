# Linux test bed: real Homebrew at the default prefix plus a Rust toolchain
# to build ferment, so both tools can be compared on the same machine.
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential ca-certificates curl file git procps sudo locales cmake clang hyperfine \
    && rm -rf /var/lib/apt/lists/* && locale-gen en_US.UTF-8
RUN useradd -m -s /bin/bash linuxbrew && echo 'linuxbrew ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/linuxbrew
USER linuxbrew
WORKDIR /home/linuxbrew
RUN NONINTERACTIVE=1 /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:/home/linuxbrew/.cargo/bin:$PATH \
    HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_INSTALL_CLEANUP=1 LANG=en_US.UTF-8
RUN brew update --quiet && brew --version
