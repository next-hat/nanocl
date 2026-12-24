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
  } > "./doc/man/$file_name.md"
  count=$((count+1))
done

echo """# Man Page

This is a collection of man pages for the projects in this repository.
It's only include man for the \`nanocl\` binary.
It is generated using \`pandoc\`.
With \`scripts/generate_man.sh\` script.

## Summary
""" > ./doc/man/readme.md

for file in ./doc/man/*.md; do
  echo "Processing $file"
  file_name=$(basename "$file")
  if [ "$file_name" = "readme.md" ]; then
    continue
  fi
  # remove .md from the file_name
  basename="${file_name%.md}"
  # replace _ and - with a space in the file name
  title=$(echo "$basename" | sed 's/[_-]/ /g; s/.*/\u&/')
  echo "* [${title}](./${file_name})" >> ./doc/man/readme.md
done
