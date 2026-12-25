f() {
  echo "$(local var)"
  var=global
}
echo $var