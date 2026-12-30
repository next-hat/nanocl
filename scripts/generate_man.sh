#!/bin/sh
## name: generate_man.sh

set -e

man_dir=$(mktemp -d)
trap 'rm -rf "$man_dir"' EXIT
NANOCL_MAN_DIR="$man_dir" cargo check --locked -p nanocl --features man-pages

count=1
for file in "$man_dir"/*.1; do
  echo "Processing $file"
  file_name=$(basename "$file" .1)
  title=$(echo "$file_name" | sed 's/^nanocl-//; s/-/ /g; s/.*/\u&/')
  pandoc --from man --to gfm < "$file" > "$man_dir/page.md"
  {
    printf '%s\n' '---' "title: ${title}" "sidebar_position: ${count}" \
      '---' '' "# ${title}" ''
    awk '
      /^# NAME/ { skip=1 }
      /^# SYNOPSIS/ { skip=0 }
      /^# (SYNOPSIS|DESCRIPTION|OPTIONS)$/ { $0="#" $0 }
      !skip
    ' "$man_dir/page.md"
    case "$file_name" in
      nanocl-cargo-resize|nanocl-job-resize|nanocl-state-apply)
        printf '\n%s\n' 'See [container limits](../container-resize.md) for units, memory risks and recovery after partial updates.'
        ;;
    esac
  } > "./doc/man/$file_name.md"
  count=$((count+1))
done

cat > ./doc/man/readme.md <<'EOF'
# Man pages

Run `scripts/generate_man.sh` to rebuild the `nanocl` command reference with Pandoc.

## Summary

EOF

for file in ./doc/man/*.md; do
  file_name=${file##*/}
  basename=${file_name%.md}
  # Keep the daemon and proxy pages, but skip removed CLI commands.
  case "$basename" in
    readme) continue ;;
    nanocl-*) [ -f "$man_dir/$basename.1" ] || continue ;;
  esac
  title=$(echo "$basename" | sed 's/[_-]/ /g; s/.*/\u&/')
  echo "* [${title}](./${file_name})" >> ./doc/man/readme.md
done
