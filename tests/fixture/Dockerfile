FROM busybox:1.37
ARG RELEASE
ARG HEALTH=health
RUN mkdir /www && echo "$RELEASE" > /www/index.html && echo ok > "/www/$HEALTH"
USER 1000
CMD ["httpd", "-f", "-p", "3000", "-h", "/www"]
