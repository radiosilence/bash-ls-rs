
      . ./scripts/release-client.sh

      source ./testing/fixtures/issue206.sh

      # shellcheck source=/dev/null
      source ./IM_NOT_THERE.sh

      # shellcheck source-path=testing/fixtures
      source missing-node.sh # source path by directive

      # shellcheck source=./testing/fixtures/install.sh
      source "$X" # source by directive

      # shellcheck source=./some-file-that-does-not-exist.sh
      source "$Y" # not source due to invalid directive

      # shellcheck source-path=SCRIPTDIR # note that this is already the behaviour of bash language server
      source ./testing/fixtures/issue101.sh

      source # not finished
      