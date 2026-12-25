f() {
 local first=value second=other
 if true; then first=changed; second=changed; fi
 echo $first $second
}
echo $first $second