. /w/base.sh
mkdir -p $1; chown steam $1
timeout 350 gosu steam python3 -X utf8 /w/lease.py $1
killwine 2>/dev/null
