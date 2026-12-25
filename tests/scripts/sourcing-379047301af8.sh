
      load test_helper # bats appends the .bash extension

      load ./test_helper.bash # explicit extension

      load "/private/tmp/claude-501/s/308476491693/scratchpad/bls/repo/testing/fixtures/bats/test_helper" # absolute path

      load ../issue101.sh # relative to the test file

      load "$SOME_VARIABLE" # dynamic loads are not supported

      load # not finished
      