import { NextResponse } from 'next/server'

export function middleware(request) {
  const response = request.nextUrl.pathname === '/mwshot' ? NextResponse.rewrite(new URL('/photo.png', request.url)) : NextResponse.next()
  response.headers.set('x-mw', '1')
  return response
}

export const config = { matcher: ['/((?!_next/static|_next/image|favicon.ico|photo.png).*)'] }
