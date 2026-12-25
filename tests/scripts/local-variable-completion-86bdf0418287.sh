f() {
  printf x | local var
  var=global
}
echo $var