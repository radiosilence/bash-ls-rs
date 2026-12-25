f() {
 local first second
 if true; then first=changed; second=changed; fi
 echo $first $second
}
echo $first $second