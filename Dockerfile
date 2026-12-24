FROM registry.gitlab.com/fdroid/fdroidserver:buildserver

ENV ANDROID_HOME=/opt/android-sdk \
    RUSTUP_HOME=/home/vagrant/.rustup \
    CARGO_HOME=/home/vagrant/.cargo \
    GRADLE_USER_HOME=/home/vagrant/.gradle \
    ANDROID_USER_HOME=/home/vagrant/.android
ENV PATH=$CARGO_HOME/bin:$PATH

USER root

RUN apt-get update && \
    apt-get install -y --no-install-recommends gcc libc6-dev rustup && \
    rm -rf /var/lib/apt/lists/*

RUN sdkmanager "ndk;28.0.13004108" "platforms;android-35" "build-tools;35.0.0"

WORKDIR /build/build/dev.davidv.withoutings

COPY rust-toolchain.toml .
RUN cargo install cargo-ndk@4.1.2 --locked && \
    mkdir -p $GRADLE_USER_HOME $ANDROID_USER_HOME && \
    chmod -R a+rwX /home/vagrant /build
