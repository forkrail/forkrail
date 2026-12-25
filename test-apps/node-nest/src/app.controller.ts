import { Body, Controller, Get, Param, Post, Query } from '@nestjs/common';
import { GreetingService } from './greeting.service';

// Constructor injection needs the decorator metadata `tsc` writes: if it's missing, `greeting` is
// undefined and GET / fails, which is what this app is here to catch.
@Controller()
export class AppController {
  constructor(private readonly greeting: GreetingService) {}

  @Get()
  home(@Query('name') name = 'world') {
    return { framework: 'nestjs', node: process.version, greeting: this.greeting.greet(name) };
  }

  @Get('items/:id')
  item(@Param('id') id: string) {
    return { id };
  }

  @Post('echo')
  echo(@Body() body: unknown) {
    console.log('echo', JSON.stringify(body));
    return body;
  }
}
