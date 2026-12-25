# Prints what bash-completion offers for the last argument, an option of the first.

# Leave the workspace first, for an empty folder, so that a relative PATH entry or a project's
# configuration changes nothing.
folder="$(mktemp -d "${TMPDIR:-/tmp}/bash-ls-rs.XXXXXXXXXX")" || exit 1
trap 'rm -rf -- "$folder"' EXIT
cd -- "$folder" || exit 1

for file in \
	"$(pkg-config --variable=completionsdir bash-completion 2>/dev/null)/../bash_completion" \
	/usr/share/bash-completion/bash_completion \
	/opt/homebrew/etc/profile.d/bash_completion.sh \
	/opt/homebrew/etc/bash_completion \
	/usr/local/etc/bash_completion; do
	if [[ -r "$file" ]]; then
		source "$file"
		break
	fi
done
declare -F _command_offset >/dev/null || declare -F _comp_command_offset >/dev/null || exit 1

COMP_LINE="$*"
COMP_WORDS=("$@")
COMP_CWORD=$((${#COMP_WORDS[@]} - 1))
COMP_POINT="${#COMP_LINE}"
COMP_WORDBREAKS=$' \t\n"\'><=;|&(:'

if declare -F _comp_command_offset >/dev/null; then
	_comp_command_offset 0 2>/dev/null
else
	_command_offset 0 2>/dev/null
fi

# Off unless asked for, because it runs the command with --help.
if ((${#COMPREPLY[@]} == 0)) && [[ "$BASH_LSP_COMPLETE_LONGOPTS" == 1 ]]; then
	if declare -F _comp_complete_longopt >/dev/null; then
		_comp_complete_longopt "${COMP_WORDS[0]}"
	else
		_longopt "${COMP_WORDS[0]}"
	fi
fi
((${#COMPREPLY[@]})) && printf '%s\n' "${COMPREPLY[@]}"
exit 0
