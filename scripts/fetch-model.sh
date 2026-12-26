#!/bin/sh
# Downloads the embedding model, pinned to one revision and checked against known
# checksums. Files that are already present and correct are left alone.
#
#   scripts/fetch-model.sh [directory]      (default: model)
#
# Changing the model means re-embedding every document: vectors from two models
# can't be compared.
set -eu

repo=minishlab/blink-8M
revision=ba7762055430a762ddaa820f27ce1595a8832783
dir=${1:-model}

digest() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d ' ' -f 1
}

fetch() {
    name=$1
    expected=$2
    if [ -f "$dir/$name" ] && [ "$(digest "$dir/$name")" = "$expected" ]; then
        echo "$name: already here"
        return
    fi
    curl --fail --silent --show-error --location --retry 3 --proto '=https' --proto-redir '=https' \
        --output "$dir/$name.part" "https://huggingface.co/$repo/resolve/$revision/$name"
    actual=$(digest "$dir/$name.part")
    if [ "$actual" != "$expected" ]; then
        rm -f "$dir/$name.part"
        echo "$name: checksum is $actual, expected $expected" >&2
        exit 1
    fi
    mv "$dir/$name.part" "$dir/$name"
    echo "$name: downloaded"
}

mkdir -p "$dir"
# The directory ignores itself, so the model can't be committed by accident.
echo '*' >"$dir/.gitignore"

fetch config.json daa72b103b89a3fe0a5620710f518b5723347301a0142eef7b0413600382fa9a
fetch tokenizer.json 37cd76732f3877bd1863b9dbc209984ebd70f8361e4e322f8d06426848e0ced1
fetch model.safetensors 9fb42e7cbc2991e70d8b0e617d5cd51a6f8acbef733a1c7ef86b458917ea870c
